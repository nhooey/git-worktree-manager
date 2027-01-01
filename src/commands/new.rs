//! `new`: create a linked worktree on a new branch and lock it in one step.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::branch_name;
use crate::checkouts::trust::{SystemTrustFs, TrustRegistry};
use crate::cli::{DefaultBranchArg, Format, FormatArg, RepositoryArg};
use crate::commands::{Status, append_event, print_json, resolve_who, warn_unreadable_backup};
use crate::config::{LayoutConfig, LayoutOverrides};
use crate::locate::Reach;
use crate::lock;
use crate::model::Note;
use crate::model::event::EventKind;
use crate::model::facts::RepositoryFacts;
use crate::model::ids::{AttentionCode, CommandName};
use crate::model::report::SCHEMA;
use crate::read;
use crate::rules::attention;
use crate::system::{Failure, System, args};
use crate::targets::{Source, Target, targets};

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// The new branch name (positional; alternative to --branch)
    #[arg(
        value_name = "branch",
        conflicts_with = "branch_opt",
        required_unless_present = "branch_opt"
    )]
    pub branch_pos: Option<String>,
    /// The new branch name (may contain `/`)
    #[arg(
        long = "branch",
        value_name = "ref",
        conflicts_with = "branch_pos",
        required_unless_present = "branch_pos"
    )]
    pub branch_opt: Option<String>,
    /// Single flat workspace directory slug (rejects `/`, `..`, empty; default: branch with `/` -> `--`)
    #[arg(long, value_name = "slug")]
    pub workspace: Option<String>,
    /// Starting commit or ref (default: origin/<default>)
    #[arg(long, visible_alias = "base", value_name = "ref")]
    pub from: Option<String>,
    /// Explicit worktree directory (overrides --workspaces-root / default layout)
    #[arg(long, value_name = "dir")]
    pub path: Option<PathBuf>,
    /// Canonical repositories root (overrides GIT_WORKTREE_MANAGER__REPOS_ROOT / config.yaml)
    #[arg(long = "repos-root", alias = "root", value_name = "dir")]
    pub repos_root: Option<PathBuf>,
    /// Linked workspaces root (overrides GIT_WORKTREE_MANAGER__WORKSPACES_ROOT / config.yaml; falls back to sibling <repo>.worktrees/)
    #[arg(long = "workspaces-root", value_name = "dir")]
    pub workspaces_root: Option<PathBuf>,
    /// Who holds the lock (default: $WORKTREE_MANAGER_WHO, $WORKTREES_WHO, or $USER)
    #[arg(long, value_name = "text")]
    pub who: Option<String>,
    /// Allow a branch name that does not follow naming rules
    #[arg(long)]
    pub allow_name: bool,
    #[command(flatten)]
    pub repository: RepositoryArg,
    #[command(flatten)]
    pub default_branch: DefaultBranchArg,
    #[command(flatten)]
    pub format: FormatArg,
}

impl Args {
    /// The resolved branch name from either positional `<branch>` or `--branch <ref>`.
    pub fn branch(&self) -> &str {
        self.branch_opt
            .as_deref()
            .or(self.branch_pos.as_deref())
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub schema: u32,
    pub command: CommandName,
    pub worktree: PathBuf,
    pub workspace: String,
    pub branch: String,
    pub from: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Note<AttentionCode>>,
}

/// Validates a single flat workspace directory slug, rejecting empty strings,
/// `.`, `..`, path separators (`/` or `\`), or embedded `..` traversal.
pub fn validate_workspace_slug(slug: &str) -> Result<String, Failure> {
    let trimmed = slug.trim();
    if trimmed.is_empty()
        || trimmed != slug
        || matches!(trimmed, "." | "..")
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed.contains("..")
        || trimmed.contains('\0')
    {
        return Err(Failure::step_failed(format!(
            "invalid --workspace slug '{slug}': must be a single flat directory segment without '/', '\\', '..', or surrounding whitespace"
        )));
    }
    Ok(trimmed.to_owned())
}

/// Deterministically derives a flat single-segment workspace slug from a branch
/// name by encoding `/` as `--` (e.g. `feat/foo` -> `feat--foo`).
pub fn derive_workspace_slug(branch: &str) -> Result<String, Failure> {
    let encoded = branch.replace('/', "--");
    validate_workspace_slug(&encoded)
}

/// Default worktree folder for `checkout` and flat `workspace_slug`:
///
/// - When both `repos_root` and `workspaces_root` are configured and `checkout`
///   lives under `repos_root`, allocates `<workspaces_root>/<relpath>/<workspace_slug>`.
/// - Otherwise falls back neutrally to sibling `<checkout>.worktrees/<workspace_slug>`.
pub fn allocate_workspace_path(
    checkout: &Path,
    workspace_slug: &str,
    repos_root: Option<&Path>,
    workspaces_root: Option<&Path>,
) -> PathBuf {
    if let (Some(repos), Some(workspaces)) = (repos_root, workspaces_root)
        && let Ok(rel) = checkout.strip_prefix(repos)
        && !rel.as_os_str().is_empty()
    {
        return workspaces.join(rel).join(workspace_slug);
    }
    default_path(checkout, workspace_slug)
}

/// Legacy sibling worktree folder `<checkout>.worktrees/<workspace_slug>`.
pub fn default_path(checkout: &Path, workspace_slug: &str) -> PathBuf {
    let mut base = checkout.as_os_str().to_os_string();
    base.push(".worktrees");
    PathBuf::from(base).join(workspace_slug)
}

/// Every existing local and remote-tracking branch short name in `facts`.
fn existing_branch_names(facts: &RepositoryFacts) -> Vec<&str> {
    let local = facts.branches.iter().map(|b| b.name.as_str());
    let remote = facts.remote_refs.iter().filter_map(|r| {
        r.name
            .strip_prefix("refs/remotes/")
            .and_then(|rest| rest.split_once('/'))
            .map(|(_, branch)| branch)
    });
    local.chain(remote).collect()
}

pub fn run(args_in: &Args, system: &mut impl System) -> Result<Status, Failure> {
    let source = match &args_in.repository.repository {
        Some(path) => Source::Repository(path),
        None => Source::Here,
    };
    let target = targets(
        system,
        source,
        args_in.default_branch.default_branch.as_deref(),
    )?
    .into_iter()
    .next()
    .ok_or_else(|| Failure::unreadable("no repository named"))?;
    let located = read::located(system, &target)?;
    let repo_folder = read::folder(system, &located.common_dir)?;
    let target = Target {
        path: repo_folder.clone(),
        reach: Reach::Here,
        ..target
    };
    let facts = read::repository(system, &target, false)?;
    warn_unreadable_backup(system, &facts);
    let branch = args_in.branch();
    let workspace_slug = match &args_in.workspace {
        Some(slug) => validate_workspace_slug(slug)?,
        None => derive_workspace_slug(branch)?,
    };
    if !args_in.allow_name {
        let existing = existing_branch_names(&facts);
        if let Err(error) = branch_name::validate_branch_name(branch, &existing) {
            return Err(Failure::step_failed(error.to_string()));
        }
    }
    let warnings = attention::stale_main(&facts);
    for warning in &warnings {
        system.warn(&format!("warning: {}", warning.detail));
    }
    let from = match &args_in.from {
        Some(reference) => reference.clone(),
        None => facts
            .default
            .as_ref()
            .map(|default| format!("origin/{}", default.branch))
            .ok_or_else(|| {
                Failure::unreadable(
                    "no default branch is known; pass --from <ref> (or --base <ref>) or --default-branch <branch>",
                )
            })?,
    };
    let layout = LayoutConfig::load(
        system,
        &LayoutOverrides {
            repos_root: args_in.repos_root.as_deref(),
            workspaces_root: args_in.workspaces_root.as_deref(),
            ..LayoutOverrides::default()
        },
    )?;
    let resolved_checkout = system
        .real_path(&facts.path)
        .unwrap_or_else(|_| facts.path.clone());
    let resolved_repos = layout
        .repos_root
        .as_deref()
        .map(|p| system.real_path(p).unwrap_or_else(|_| p.to_path_buf()));
    let resolved_workspaces = layout
        .workspaces_root
        .as_deref()
        .map(|p| system.real_path(p).unwrap_or_else(|_| p.to_path_buf()));

    let dir = match &args_in.path {
        Some(path) => path.clone(),
        None => allocate_workspace_path(
            &resolved_checkout,
            &workspace_slug,
            resolved_repos.as_deref(),
            resolved_workspaces.as_deref(),
        ),
    };
    if let Some(parent) = dir.parent() {
        system.create_dir(parent)?;
    }
    let who = resolve_who(args_in.who.as_deref(), system.environment());
    let reason = lock::format_reason(&who, system.now());

    let done = system.git(
        &facts.path,
        &args([
            OsStr::new("worktree"),
            OsStr::new("add"),
            OsStr::new("--lock"),
            OsStr::new("--reason"),
            OsStr::new(&reason),
            OsStr::new("-b"),
            OsStr::new(branch),
            dir.as_os_str(),
            OsStr::new(&from),
        ]),
    )?;
    if !done.success() {
        return Err(Failure::step_failed(format!(
            "git worktree add exited {}: {}",
            done.code,
            done.stderr.trim()
        )));
    }
    let worktree = system.real_path(&dir).unwrap_or(dir);

    // Propagate per-workspace trust to installed harnesses for this exact
    // linked worktree only when the parent repository checkout is already
    // trusted, never auto-trusting forks or untrusted repositories.
    let mut parent_paths = vec![resolved_checkout.clone()];
    if facts.path != resolved_checkout {
        parent_paths.push(facts.path.clone());
    }
    let trust_registry = TrustRegistry::default_adapters();
    let trust_res = {
        let mut fs = SystemTrustFs::new(system);
        trust_registry.register_if_parent_trusted(&mut fs, &parent_paths, &worktree)
    };
    if let Err(error) = trust_res {
        system.warn(&format!(
            "warning: failed to register workspace trust for {}: {}",
            worktree.display(),
            error.detail
        ));
    }

    append_event(
        system,
        &facts.common_dir,
        EventKind::WorktreeNew {
            worktree: worktree.clone(),
            branch: branch.to_owned(),
            from: from.clone(),
            reason: reason.clone(),
        },
    );

    let report = Report {
        schema: SCHEMA,
        command: CommandName::New,
        worktree: worktree.clone(),
        workspace: workspace_slug,
        branch: branch.to_owned(),
        from,
        reason,
        warnings,
    };
    match args_in.format.effective_format() {
        Format::Text => system.print(&format!("{}\n", worktree.display()))?,
        Format::Json => print_json(system, &report)?,
    }
    Ok(Status::Done)
}
