//! Read-only filesystem and git checkout observer.
//!
//! Walks the configured canonical checkout root and optional legacy migration
//! roots without descending into `.git/`, legacy sibling `<repo>.worktrees/`
//! containers, or the configured `--workspaces-root` directory.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::catalog::{ParsedRemote, parse_remote_url_with_aliases};
use crate::system::{Failure, FileId, FileKind, System, args as git_args};

/// Active git lock or in-progress operation marker files that forbid moving a
/// repository.
pub const GIT_LOCK_FILES: [&str; 6] = [
    "index.lock",
    "MERGE_HEAD",
    "REBASE_HEAD",
    "CHERRY_PICK_HEAD",
    "REVERT_HEAD",
    "BISECT_LOG",
];

/// Immutable observation of one discovered local git checkout.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedCheckout {
    pub path: PathBuf,
    pub git_dir: PathBuf,
    pub origin_url: Option<String>,
    pub parsed_origin: Option<ParsedRemote>,
    pub head_commit: Option<String>,
    pub head_branch: Option<String>,
    pub dirty: bool,
    pub untracked: bool,
    pub unpushed_commits: u64,
    pub stash_count: u64,
    pub worktrees: Vec<PathBuf>,
    pub active_locks: Vec<String>,
    pub core_hooks_path: Option<PathBuf>,
    pub has_idea_dir: bool,
    pub has_direnv_dir: bool,
    pub has_envrc: bool,
    pub volume: Option<u64>,
    pub in_canonical_root: bool,
}

impl ObservedCheckout {
    /// Whether the checkout has any local-only state that must never be
    /// discarded silently.
    pub fn has_local_only_state(&self) -> bool {
        self.dirty || self.untracked || self.unpushed_commits > 0 || self.stash_count > 0
    }
}

/// Immutable snapshot of all checkouts discovered across the canonical and
/// legacy roots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservedCheckouts {
    pub canonical_root: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspaces_root: Option<PathBuf>,
    pub legacy_roots: Vec<PathBuf>,
    pub canonical_root_volume: Option<u64>,
    pub checkouts: Vec<ObservedCheckout>,
}

/// Observes checkouts fresh from the filesystem and git state.
pub fn observe_checkouts(
    system: &impl System,
    canonical_root: &Path,
    workspaces_root: Option<&Path>,
    legacy_roots: &[PathBuf],
) -> Result<ObservedCheckouts, Failure> {
    observe_checkouts_with_aliases(
        system,
        canonical_root,
        workspaces_root,
        legacy_roots,
        &BTreeMap::new(),
    )
}

/// Observes checkouts with custom SSH host alias mappings (`alias -> canonical_fqdn`).
pub fn observe_checkouts_with_aliases(
    system: &impl System,
    canonical_root: &Path,
    workspaces_root: Option<&Path>,
    legacy_roots: &[PathBuf],
    ssh_aliases: &BTreeMap<String, String>,
) -> Result<ObservedCheckouts, Failure> {
    let canonical_root_volume = existing_volume(system, canonical_root);
    let workspaces_root_id = match workspaces_root {
        Some(ws) => system.file_id(ws)?,
        None => None,
    };
    let mut seen_ids = BTreeSet::<FileId>::new();
    let mut seen_paths = BTreeSet::<PathBuf>::new();
    let mut checkouts = Vec::new();

    if is_real_dir(system, canonical_root)? {
        walk_root(
            system,
            canonical_root,
            workspaces_root,
            workspaces_root_id,
            true,
            ssh_aliases,
            &mut seen_ids,
            &mut seen_paths,
            &mut checkouts,
        )?;
    }

    for legacy_root in legacy_roots {
        if is_real_dir(system, legacy_root)? {
            walk_root(
                system,
                legacy_root,
                workspaces_root,
                workspaces_root_id,
                false,
                ssh_aliases,
                &mut seen_ids,
                &mut seen_paths,
                &mut checkouts,
            )?;
        }
    }

    checkouts.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(ObservedCheckouts {
        canonical_root: canonical_root.to_path_buf(),
        workspaces_root: workspaces_root.map(Path::to_path_buf),
        legacy_roots: legacy_roots.to_vec(),
        canonical_root_volume,
        checkouts,
    })
}

fn is_real_dir(system: &impl System, path: &Path) -> Result<bool, Failure> {
    Ok(matches!(
        system.metadata(path)?,
        Some(meta) if meta.kind == FileKind::Dir
    ))
}

fn existing_volume(system: &impl System, path: &Path) -> Option<u64> {
    let mut current = Some(path);
    while let Some(candidate) = current {
        if let Ok(vol) = system.volume(candidate) {
            return Some(vol);
        }
        current = candidate.parent();
    }
    None
}

/// Recursively walks `dir` to discover standalone VCS repositories by `.git`
/// or `.jj` markers rather than fixed path depth.
#[allow(clippy::too_many_arguments)]
fn walk_root(
    system: &impl System,
    dir: &Path,
    workspaces_root: Option<&Path>,
    workspaces_root_id: Option<FileId>,
    in_canonical_root: bool,
    ssh_aliases: &BTreeMap<String, String>,
    seen_ids: &mut BTreeSet<FileId>,
    seen_paths: &mut BTreeSet<PathBuf>,
    out: &mut Vec<ObservedCheckout>,
) -> Result<(), Failure> {
    if is_inside_workspaces_root(system, dir, workspaces_root, workspaces_root_id)? {
        return Ok(());
    }
    let entries = system.list_dir(dir)?;
    for name in entries {
        let name_str = name.to_string_lossy();
        if should_skip_dir_name(&name_str) {
            continue;
        }
        let child = dir.join(&name);
        if is_inside_workspaces_root(system, &child, workspaces_root, workspaces_root_id)? {
            continue;
        }
        let Some(meta) = system.metadata(&child)? else {
            continue;
        };
        // Never follow symlinks (such as compatibility symlinks at old paths).
        if meta.kind != FileKind::Dir {
            continue;
        }

        let dot_git = child.join(".git");
        let dot_jj = child.join(".jj");
        match system.metadata(&dot_git)? {
            Some(git_meta) if git_meta.kind == FileKind::Dir => {
                if record_seen(system, &child, seen_ids, seen_paths)? {
                    out.push(inspect_checkout(
                        system,
                        &child,
                        &dot_git,
                        in_canonical_root,
                        ssh_aliases,
                    )?);
                }
            }
            Some(git_meta) if git_meta.kind == FileKind::File => {
                // Linked worktrees have a `.git` file pointing at
                // `.../worktrees/<name>`; do not treat them as standalone repos.
                if is_linked_worktree_gitfile(system, &dot_git)? {
                    continue;
                }
                if record_seen(system, &child, seen_ids, seen_paths)? {
                    let git_dir = resolve_gitdir_file(system, &child, &dot_git)?;
                    out.push(inspect_checkout(
                        system,
                        &child,
                        &git_dir,
                        in_canonical_root,
                        ssh_aliases,
                    )?);
                }
            }
            _ if matches!(system.metadata(&dot_jj)?, Some(jj_meta) if jj_meta.kind == FileKind::Dir) =>
            {
                // Pure Jujutsu repository (no `.git`): treat `.jj` as a repo boundary.
                if record_seen(system, &child, seen_ids, seen_paths)? {
                    out.push(inspect_checkout(
                        system,
                        &child,
                        &dot_jj,
                        in_canonical_root,
                        ssh_aliases,
                    )?);
                }
            }
            _ => {
                walk_root(
                    system,
                    &child,
                    workspaces_root,
                    workspaces_root_id,
                    in_canonical_root,
                    ssh_aliases,
                    seen_ids,
                    seen_paths,
                    out,
                )?;
            }
        }
    }
    Ok(())
}

fn is_inside_workspaces_root(
    system: &impl System,
    candidate: &Path,
    workspaces_root: Option<&Path>,
    workspaces_root_id: Option<FileId>,
) -> Result<bool, Failure> {
    let Some(ws_root) = workspaces_root else {
        return Ok(false);
    };
    if candidate.starts_with(ws_root) {
        return Ok(true);
    }
    if let Some(ws_id) = workspaces_root_id
        && system.file_id(candidate)? == Some(ws_id)
    {
        return Ok(true);
    }
    Ok(false)
}

fn should_skip_dir_name(name: &str) -> bool {
    name == ".git"
        || name == ".jj"
        || name.ends_with(".worktrees")
        || name == "node_modules"
        || name == "target"
        || name == ".direnv"
        || name == ".idea"
}

fn record_seen(
    system: &impl System,
    path: &Path,
    seen_ids: &mut BTreeSet<FileId>,
    seen_paths: &mut BTreeSet<PathBuf>,
) -> Result<bool, Failure> {
    if let Some(id) = system.file_id(path)?
        && !seen_ids.insert(id)
    {
        return Ok(false);
    }
    Ok(seen_paths.insert(path.to_path_buf()))
}

fn is_linked_worktree_gitfile(system: &impl System, dot_git: &Path) -> Result<bool, Failure> {
    let Some(bytes) = system.read_file(dot_git)? else {
        return Ok(false);
    };
    let text = String::from_utf8_lossy(&bytes);
    let Some(target) = text.trim().strip_prefix("gitdir:") else {
        return Ok(false);
    };
    let target = target.trim();
    Ok(target.contains("/worktrees/") || target.contains("\\worktrees\\"))
}

fn resolve_gitdir_file(
    system: &impl System,
    repo_path: &Path,
    dot_git: &Path,
) -> Result<PathBuf, Failure> {
    if let Some(bytes) = system.read_file(dot_git)? {
        let text = String::from_utf8_lossy(&bytes);
        if let Some(target) = text.trim().strip_prefix("gitdir:") {
            let path = PathBuf::from(target.trim());
            return Ok(if path.is_absolute() {
                path
            } else {
                repo_path.join(path)
            });
        }
    }
    Ok(dot_git.to_path_buf())
}

fn inspect_checkout(
    system: &impl System,
    path: &Path,
    git_dir: &Path,
    in_canonical_root: bool,
    ssh_aliases: &BTreeMap<String, String>,
) -> Result<ObservedCheckout, Failure> {
    let origin_url = git_stdout_opt(
        system,
        path,
        &["config", "--local", "--get", "remote.origin.url"],
    )?;
    let parsed_origin = origin_url
        .as_deref()
        .and_then(|url| parse_remote_url_with_aliases(url, ssh_aliases));
    let head_commit = git_stdout_opt(system, path, &["rev-parse", "--verify", "--quiet", "HEAD"])?;
    let head_branch = git_stdout_opt(
        system,
        path,
        &["symbolic-ref", "--quiet", "--short", "HEAD"],
    )?;

    let (dirty, untracked) = read_status_flags(system, path)?;
    let unpushed_commits = read_unpushed_count(system, path)?;
    let stash_count = read_stash_count(system, path)?;
    let worktrees = read_linked_worktrees(system, path)?;
    let active_locks = detect_active_locks(system, git_dir)?;
    let core_hooks_path = git_stdout_opt(
        system,
        path,
        &["config", "--local", "--get", "core.hooksPath"],
    )?
    .map(PathBuf::from);

    let has_idea_dir = system.metadata(&path.join(".idea"))?.is_some();
    let has_direnv_dir = system.metadata(&path.join(".direnv"))?.is_some();
    let has_envrc = system.metadata(&path.join(".envrc"))?.is_some();
    let volume = system.volume(path).ok();

    Ok(ObservedCheckout {
        path: path.to_path_buf(),
        git_dir: git_dir.to_path_buf(),
        origin_url,
        parsed_origin,
        head_commit,
        head_branch,
        dirty,
        untracked,
        unpushed_commits,
        stash_count,
        worktrees,
        active_locks,
        core_hooks_path,
        has_idea_dir,
        has_direnv_dir,
        has_envrc,
        volume,
        in_canonical_root,
    })
}

fn git_stdout_opt(
    system: &impl System,
    dir: &Path,
    argv: &[&str],
) -> Result<Option<String>, Failure> {
    let done = system.git(dir, &git_args(argv))?;
    if !done.success() {
        return Ok(None);
    }
    let text = String::from_utf8_lossy(&done.stdout).trim().to_owned();
    Ok((!text.is_empty()).then_some(text))
}

fn read_status_flags(system: &impl System, dir: &Path) -> Result<(bool, bool), Failure> {
    let done = system.git(dir, &git_args(["status", "--porcelain=v1"]))?;
    if !done.success() {
        return Ok((false, false));
    }
    let text = String::from_utf8_lossy(&done.stdout);
    let mut dirty = false;
    let mut untracked = false;
    for line in text.lines() {
        if line.is_empty() {
            continue;
        }
        if line.starts_with("?? ") {
            untracked = true;
        } else {
            dirty = true;
        }
    }
    Ok((dirty, untracked))
}

fn read_unpushed_count(system: &impl System, dir: &Path) -> Result<u64, Failure> {
    let done = system.git(
        dir,
        &git_args(["rev-list", "--branches", "--not", "--remotes", "--count"]),
    )?;
    if !done.success() {
        return Ok(0);
    }
    Ok(String::from_utf8_lossy(&done.stdout)
        .trim()
        .parse::<u64>()
        .unwrap_or(0))
}

fn read_stash_count(system: &impl System, dir: &Path) -> Result<u64, Failure> {
    let done = system.git(dir, &git_args(["stash", "list"]))?;
    if !done.success() {
        return Ok(0);
    }
    Ok(String::from_utf8_lossy(&done.stdout)
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count() as u64)
}

fn read_linked_worktrees(system: &impl System, main_path: &Path) -> Result<Vec<PathBuf>, Failure> {
    let done = system.git(main_path, &git_args(["worktree", "list", "--porcelain"]))?;
    if !done.success() {
        return Ok(Vec::new());
    }
    let main_real = system
        .real_path(main_path)
        .unwrap_or_else(|_| main_path.to_path_buf());
    let text = String::from_utf8_lossy(&done.stdout);
    let mut linked = Vec::new();
    for line in text.lines() {
        let Some(raw) = line.strip_prefix("worktree ") else {
            continue;
        };
        let wt_path = PathBuf::from(raw.trim());
        let wt_real = system
            .real_path(&wt_path)
            .unwrap_or_else(|_| wt_path.clone());
        if wt_path != main_path && wt_real != main_real {
            linked.push(wt_path);
        }
    }
    linked.sort();
    Ok(linked)
}

/// Checks `git_dir` for active git lock files or in-progress operation markers
/// (`index.lock`, `MERGE_HEAD`, `REBASE_HEAD`, `CHERRY_PICK_HEAD`,
/// `REVERT_HEAD`, `BISECT_LOG`, and `refs/**/*.lock`).
pub fn detect_active_locks(system: &impl System, git_dir: &Path) -> Result<Vec<String>, Failure> {
    let mut locks = Vec::new();
    for marker in GIT_LOCK_FILES {
        if system.metadata(&git_dir.join(marker))?.is_some() {
            locks.push(marker.to_owned());
        }
    }
    let refs_dir = git_dir.join("refs");
    if is_real_dir(system, &refs_dir)? {
        collect_ref_locks(system, git_dir, &refs_dir, &mut locks)?;
    }
    locks.sort();
    Ok(locks)
}

fn collect_ref_locks(
    system: &impl System,
    git_dir: &Path,
    dir: &Path,
    locks: &mut Vec<String>,
) -> Result<(), Failure> {
    for name in system.list_dir(dir)? {
        let child = dir.join(&name);
        let Some(meta) = system.metadata(&child)? else {
            continue;
        };
        match meta.kind {
            FileKind::Dir => collect_ref_locks(system, git_dir, &child, locks)?,
            FileKind::File if name.to_string_lossy().ends_with(".lock") => {
                let rel = child
                    .strip_prefix(git_dir)
                    .unwrap_or(&child)
                    .to_string_lossy()
                    .into_owned();
                locks.push(rel);
            }
            _ => {}
        }
    }
    Ok(())
}
