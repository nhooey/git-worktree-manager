//! The reading edge: a repository's facts and settings, through gitoxide,
//! with `ps` and the file system behind the system edge. It writes
//! nothing: no ref, object, index, lock or file time.

mod branches;
mod commits;
mod worktrees;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::backup;
use crate::locate::{Located, Reach, locate};
use crate::model::Oid;
use crate::model::facts::{CommitDistance, DefaultFacts, RefFacts, RepositoryFacts};
use crate::model::ids::{DefaultSource, ErrorCode};
use crate::model::settings::Settings;
use crate::names::{self, SettingKey};
use crate::system::{Failure, System};
use crate::targets::Target;

/// The remote whose `HEAD` and tracking refs name the default branch.
const ORIGIN: &str = "refs/remotes/origin/";

/// Bytes of decoded objects kept between lookups: the merge bases and
/// tree diffs read the same commits and trees again and again.
const OBJECT_CACHE: usize = 16 * 1024 * 1024;

/// Where `target`'s repository is; fails as not a repository when there
/// is none.
pub fn located(system: &impl System, target: &Target) -> Result<Located, Failure> {
    locate(system, &target.path, target.reach)?.ok_or_else(|| {
        Failure::new(
            ErrorCode::NotARepository,
            format!("{} is not in a git repository", target.path.display()),
        )
    })
}

/// The main checkout's folder, as a real path; None for a bare repository.
fn main_folder(
    system: &impl System,
    repository: &gix::Repository,
) -> Result<Option<PathBuf>, Failure> {
    repository
        .workdir()
        .filter(|_| !repository.is_bare())
        .map(|dir| system.real_path(dir))
        .transpose()
}

/// The folder of the repository whose common git directory is
/// `common_dir`: its main checkout, or a bare repository's own folder.
pub fn folder(system: &impl System, common_dir: &Path) -> Result<PathBuf, Failure> {
    let main = main_folder(system, &open(common_dir)?)?;
    Ok(main.unwrap_or_else(|| common_dir.to_owned()))
}

/// A registered linked worktree's resolved path and parsed lock (if any).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeLockInfo {
    pub path: PathBuf,
    pub lock: Option<crate::lock::Lock>,
}

/// Reads the main checkout folder (when non-bare) and the registered linked
/// worktrees with their parsed locks for `common_dir`, without scanning
/// branches, ancestry, backups, or working-tree status.
pub fn worktree_locks(
    system: &impl System,
    common_dir: &Path,
) -> Result<(Option<PathBuf>, Vec<WorktreeLockInfo>), Failure> {
    let repository = open(common_dir)?;
    let main = main_folder(system, &repository)?;
    let zone = system.time_zone();
    let linked = repository
        .worktrees()
        .map_err(|e| failing(common_dir)(&e))?
        .into_iter()
        .filter_map(|proxy| {
            let base = proxy.base().ok()?;
            let path = system.real_path(&base).unwrap_or(base);
            let lock = proxy.is_locked().then(|| {
                let reason = proxy.lock_reason().unwrap_or_default().to_string();
                crate::lock::parse(&reason, &zone)
            });
            Some(WorktreeLockInfo { path, lock })
        })
        .collect();
    Ok((main, linked))
}

/// Everything the rules read about `target`'s repository; bytes on disk
/// only when `size` is set.
pub fn repository(
    system: &impl System,
    target: &Target,
    size: bool,
) -> Result<RepositoryFacts, Failure> {
    repository_with_options(system, target, size, false).map(|(facts, _)| facts)
}

/// Like [`repository`], and also computes each linked worktree's ahead/behind
/// commit distance against `origin/<default>`.
pub fn repository_with_distances(
    system: &impl System,
    target: &Target,
    size: bool,
) -> Result<(RepositoryFacts, BTreeMap<PathBuf, CommitDistance>), Failure> {
    repository_with_options(system, target, size, true)
}

fn repository_with_options(
    system: &impl System,
    target: &Target,
    size: bool,
    with_distances: bool,
) -> Result<(RepositoryFacts, BTreeMap<PathBuf, CommitDistance>), Failure> {
    let common_dir = located(system, target)?.common_dir;
    let repository = open(&common_dir)?;
    let bare = repository.is_bare();
    let main = main_folder(system, &repository)?;
    let default = default_branch(&repository, &target.default_branches)?;
    let listed = worktrees::list(&repository, &common_dir, main.as_deref())?;
    let tips = branches::tips(&repository)?;
    let commits: BTreeSet<gix::ObjectId> = tips
        .iter()
        .map(|(_, tip)| *tip)
        .chain(listed.iter().filter_map(worktrees::Listed::head))
        .collect();
    let ancestry =
        commits::Ancestry::read(&repository, default.as_ref().map(|d| d.oid.0), &commits)
            .map_err(|e| failing(&common_dir)(&e))?;
    let origin_url = repository
        .config_snapshot()
        .string("remote.origin.url")
        .map(|url| url.to_string());
    let backup_path = backup::location(
        system.environment(),
        origin_url.as_deref(),
        &names::repository_name(&common_dir),
    )
    .ok_or_else(|| Failure::unreadable("HOME is unset, so the local backup has no place"))?;
    let backup_tips: BTreeSet<Oid> = commits.iter().copied().map(Oid::from).collect();
    let worktrees = worktrees::read(
        system,
        &listed,
        &common_dir,
        main.as_deref(),
        &ancestry,
        size,
    );
    let distances = if with_distances {
        worktrees
            .iter()
            .filter(|w| !w.main)
            .filter_map(|w| {
                let head = w.head.as_ref()?;
                let distance = ancestry.distance(&repository, head.oid.0)?;
                Some((w.path.clone(), distance))
            })
            .collect()
    } else {
        BTreeMap::new()
    };
    let facts = RepositoryFacts {
        path: main.clone().unwrap_or_else(|| common_dir.clone()),
        bare,
        worktrees,
        branches: branches::read(&repository, &tips, &ancestry)?,
        remote_refs: remote_refs(&repository).map_err(|e| failing(&common_dir)(&e))?,
        backup: backup::read_optional(system, &backup_path, &backup_tips)?,
        default,
        common_dir,
    };
    Ok((facts, distances))
}

/// What `hook install` and `hook uninstall` read from the repository's git
/// config and refs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookConfig {
    /// Raw `core.hooksPath` from git config, if configured.
    pub hooks_path: Option<String>,
    /// The default branch's remote-tracking ref (e.g. `refs/remotes/origin/main`),
    /// if a default branch is known.
    pub default_ref: Option<String>,
}

/// Reads `core.hooksPath` and the default branch ref for the repository whose
/// common git directory is `common_dir`.
pub fn hook_config(
    common_dir: &Path,
    named: &[(DefaultSource, String)],
) -> Result<HookConfig, Failure> {
    let repository = open(common_dir)?;
    let hooks_path = repository
        .config_snapshot()
        .string("core.hooksPath")
        .map(|value| value.to_string());
    let default_ref = default_branch(&repository, named)?.map(|found| found.reference);
    Ok(HookConfig {
        hooks_path,
        default_ref,
    })
}

/// Reads a single repository-local git config value (`Source::Local` only)
/// from the repository whose common git directory is `common_dir`.
pub fn local_config(common_dir: &Path, key: &str) -> Result<Option<String>, Failure> {
    let repository = open(common_dir)?;
    let config = repository.config_snapshot();
    let value = config
        .plumbing()
        .string_filter(key, &mut |meta: &gix::config::file::Metadata| {
            meta.source == gix::config::Source::Local
        })
        .map(|value| value.to_string());
    Ok(value)
}

/// `worktreeManager.*` from the git config of the repository whose common
/// git directory is `common_dir`.
pub fn settings(common_dir: &Path) -> Result<Settings, Failure> {
    let repository = open(common_dir)?;
    let config = repository.config_snapshot();
    let values: Vec<(SettingKey, String)> = SettingKey::ALL
        .iter()
        .flat_map(|key| {
            config
                .plumbing()
                .strings(key.config_key().as_str())
                .unwrap_or_default()
                .into_iter()
                .map(|value| (*key, value.to_string()))
        })
        .collect();
    Ok(Settings::from_config(&values))
}

/// An error as a failure at `at`.
fn failing(at: &Path) -> impl Fn(&dyn std::fmt::Display) -> Failure + '_ {
    move |error| Failure::unreadable(format!("{}: {error}", at.display()))
}

fn open(git_dir: &Path) -> Result<gix::Repository, Failure> {
    crate::locate::open(git_dir)
        .map(|mut repository| {
            repository.object_cache_size_if_unset(OBJECT_CACHE);
            repository
        })
        .map_err(|e| failing(git_dir)(&e))
}

/// What kind of git checkout a path sits in.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WorktreeKind {
    Main,
    Linked,
    Bare,
    None,
}

/// The minimal facts `guard` needs to decide whether to warn or block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardFacts {
    pub worktree: Option<PathBuf>,
    pub worktree_kind: WorktreeKind,
    pub repository_name: Option<String>,
    pub branch: Option<String>,
    pub default_branch: Option<String>,
    pub dirty: bool,
}

/// Fast preflight read for `guard`: locates the checkout at `path` and only
/// opens the repository or checks working-tree status when `path` is inside
/// the primary (main) checkout.
pub fn guard_facts(
    system: &impl System,
    path: &Path,
    fallback_default: Option<&str>,
) -> Result<GuardFacts, Failure> {
    let Some(located) = locate(system, path, Reach::Upward)? else {
        return Ok(GuardFacts {
            worktree: None,
            worktree_kind: WorktreeKind::None,
            repository_name: None,
            branch: None,
            default_branch: None,
            dirty: false,
        });
    };
    let repository_name = Some(names::repository_name(&located.common_dir));
    let Some(worktree) = located.worktree else {
        return Ok(GuardFacts {
            worktree: None,
            worktree_kind: WorktreeKind::Bare,
            repository_name,
            branch: None,
            default_branch: None,
            dirty: false,
        });
    };
    if located.git_dir != located.common_dir {
        return Ok(GuardFacts {
            worktree: Some(worktree),
            worktree_kind: WorktreeKind::Linked,
            repository_name,
            branch: None,
            default_branch: None,
            dirty: false,
        });
    }
    let repository = open(&worktree)?;
    let (branch, _) = worktrees::head(&repository);
    let default_branch =
        origin_head_branch(&repository)?.or_else(|| fallback_default.map(str::to_owned));
    let dirty = worktrees::is_dirty(&repository).map_err(|e| failing(&worktree)(&e))?;
    Ok(GuardFacts {
        worktree: Some(worktree),
        worktree_kind: WorktreeKind::Main,
        repository_name,
        branch,
        default_branch,
        dirty,
    })
}

/// The branch `refs/remotes/origin/HEAD` points to, if it is a symbolic ref
/// under `refs/remotes/origin/`.
fn origin_head_branch(repository: &gix::Repository) -> Result<Option<String>, Failure> {
    let failed = failing(repository.git_dir());
    Ok(repository
        .try_find_reference(format!("{ORIGIN}HEAD").as_str())
        .map_err(|e| failed(&e))?
        .and_then(|head| match head.target() {
            gix::refs::TargetRef::Symbolic(name) => name
                .as_bstr()
                .to_string()
                .strip_prefix(ORIGIN)
                .map(str::to_owned),
            gix::refs::TargetRef::Object(_) => None,
        }))
}

/// The default branch: the target of `refs/remotes/origin/HEAD`, else each
/// of the target's names in turn; the first whose remote-tracking ref
/// holds a commit.
fn default_branch(
    repository: &gix::Repository,
    named: &[(DefaultSource, String)],
) -> Result<Option<DefaultFacts>, Failure> {
    let failed = failing(repository.git_dir());
    let origin_head =
        origin_head_branch(repository)?.map(|branch| (DefaultSource::OriginHead, branch));
    origin_head
        .into_iter()
        .chain(named.iter().cloned())
        .map(|(source, branch)| {
            let reference = format!("{ORIGIN}{branch}");
            // A name that can't be a ref names no branch.
            let Ok(full) = gix::refs::FullName::try_from(reference.as_str()) else {
                return Ok(None);
            };
            let found = repository
                .try_find_reference(full.as_ref())
                .map_err(|e| failed(&e))?;
            Ok(found
                .and_then(|mut found| found.peel_to_commit().ok())
                .map(|commit| DefaultFacts {
                    branch,
                    reference,
                    oid: commit.id.into(),
                    source,
                }))
        })
        .find_map(Result::transpose)
        .transpose()
}

/// Every remote-tracking ref but the remotes' `HEAD`s.
fn remote_refs(repository: &gix::Repository) -> gix::Result<Vec<RefFacts>> {
    repository
        .references()?
        .remote_branches()?
        .filter_map(|reference| {
            reference
                .and_then(|mut reference| {
                    let name = reference.name().as_bstr().to_string();
                    (!name.ends_with("/HEAD"))
                        .then(|| {
                            reference.peel_to_id().map(|id| RefFacts {
                                name,
                                oid: id.detach().into(),
                            })
                        })
                        .transpose()
                })
                .transpose()
        })
        .collect()
}
