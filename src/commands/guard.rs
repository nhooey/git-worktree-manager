//! `guard`: fast preflight check that warns or blocks when running in a
//! dirty primary (main) checkout or a primary checkout on the default branch
//! instead of an isolated linked `*.worktrees/` worktree.

use std::path::{Path, PathBuf};

use clap::ValueEnum;
use serde::Serialize;

use crate::cli::{DefaultBranchArg, Format, FormatArg, RepositoryArg};
use crate::commands::{Status, print_json};
use crate::config::{LayoutConfig, LayoutOverrides};
use crate::model::ids::CommandName;
use crate::model::report::SCHEMA;
use crate::names::PROGRAM;
use crate::read::{self, GuardFacts, WorktreeKind};
use crate::system::{Failure, System};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Mode {
    /// Emit a warning and exit 0 when triggered
    #[default]
    Remind,
    /// Emit a refusal and exit 1 when triggered
    Block,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum GuardStatus {
    Ok,
    Remind,
    Blocked,
}

string_enum! {
    /// Why `guard` triggered on a primary (main) checkout.
    pub enum GuardReason {
        DirtyMainCheckout => "dirty-main-checkout",
        MainOnDefaultBranch => "main-on-default-branch",
    }
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
#[command(
    after_help = format!(
        "Exits 0 silently inside a linked *.worktrees/ worktree, outside a repository, \
         or in a clean main checkout on a non-default branch. When triggered in --mode remind \
         (default), prints a warning to standard error and exits 0; in --mode block, prints \
         a refusal to standard error and exits 1.\n\n\
         Example: {PROGRAM} guard --mode block"
    )
)]
pub struct Args {
    /// Whether to warn and exit 0 (remind) or refuse and exit 1 (block)
    #[arg(long, value_enum, value_name = "mode", default_value_t)]
    pub mode: Mode,
    /// Canonical repositories root (overrides GIT_WORKTREE_MANAGER__REPOS_ROOT / config.yaml)
    #[arg(long = "repos-root", alias = "root", value_name = "dir")]
    pub repos_root: Option<PathBuf>,
    /// Linked workspaces root (overrides GIT_WORKTREE_MANAGER__WORKSPACES_ROOT / config.yaml)
    #[arg(long = "workspaces-root", value_name = "dir")]
    pub workspaces_root: Option<PathBuf>,
    #[command(flatten)]
    pub repository: RepositoryArg,
    #[command(flatten)]
    pub default_branch: DefaultBranchArg,
    #[command(flatten)]
    pub format: FormatArg,
}

/// What `guard --format json` prints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub schema: u32,
    pub command: CommandName,
    pub mode: Mode,
    pub status: GuardStatus,
    pub triggered: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<PathBuf>,
    pub worktree_kind: WorktreeKind,
    pub in_worktrees_dir: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    pub dirty: bool,
    pub reasons: Vec<GuardReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suggested_worktree: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Whether `path` sits under a sibling `*.worktrees` directory.
pub fn is_in_worktrees_dir(path: &Path) -> bool {
    is_in_worktrees_dir_with_root(path, None)
}

/// Whether `path` sits under a configured `workspaces_root` or under a sibling
/// `*.worktrees` directory.
pub fn is_in_worktrees_dir_with_root(path: &Path, workspaces_root: Option<&Path>) -> bool {
    if let Some(root) = workspaces_root
        && path != root
        && path.starts_with(root)
    {
        return true;
    }
    path.ancestors().skip(1).any(|ancestor| {
        ancestor
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.ends_with(".worktrees"))
    })
}

/// Whether `branch` is the default branch, falling back to `main` / `master`
/// when neither `origin/HEAD` nor `--default-branch` names one.
fn is_on_default_branch(branch: Option<&str>, default_branch: Option<&str>) -> bool {
    match (branch, default_branch) {
        (Some(current), Some(default)) => current == default,
        (Some(current), None) => matches!(current, "main" | "master"),
        (None, _) => false,
    }
}

/// Pure decision over `facts` and `mode`.
pub fn evaluate(facts: &GuardFacts, mode: Mode) -> Report {
    evaluate_with_roots(facts, mode, None, None)
}

/// Pure decision over `facts`, `mode`, and optional `repos_root` / `workspaces_root`.
pub fn evaluate_with_roots(
    facts: &GuardFacts,
    mode: Mode,
    repos_root: Option<&Path>,
    workspaces_root: Option<&Path>,
) -> Report {
    let in_worktrees_dir = facts
        .worktree
        .as_deref()
        .is_some_and(|wt| is_in_worktrees_dir_with_root(wt, workspaces_root));
    let mut reasons = Vec::new();
    if facts.worktree_kind == WorktreeKind::Main {
        if facts.dirty {
            reasons.push(GuardReason::DirtyMainCheckout);
        }
        if is_on_default_branch(facts.branch.as_deref(), facts.default_branch.as_deref()) {
            reasons.push(GuardReason::MainOnDefaultBranch);
        }
    }
    let triggered = !reasons.is_empty();
    let status = if !triggered {
        GuardStatus::Ok
    } else if mode == Mode::Block {
        GuardStatus::Blocked
    } else {
        GuardStatus::Remind
    };
    let effective_default = facts.default_branch.clone().or_else(|| {
        facts
            .branch
            .as_deref()
            .filter(|b| matches!(*b, "main" | "master"))
            .map(str::to_owned)
    });
    let suggested_worktree = triggered.then(|| {
        if let (Some(wt), Some(repos), Some(workspaces)) =
            (facts.worktree.as_deref(), repos_root, workspaces_root)
            && let Ok(rel) = wt.strip_prefix(repos)
            && !rel.as_os_str().is_empty()
        {
            return format!("{}/<workspace>", workspaces.join(rel).display());
        }
        let repo = facts
            .repository_name
            .as_deref()
            .filter(|name| !name.is_empty())
            .unwrap_or("<repo>");
        format!("../{repo}.worktrees/<branch>")
    });
    let message = suggested_worktree.as_deref().map(|suggested| {
        render_message(
            facts,
            mode,
            &reasons,
            effective_default.as_deref(),
            suggested,
        )
    });

    Report {
        schema: SCHEMA,
        command: CommandName::Guard,
        mode,
        status,
        triggered,
        worktree: facts.worktree.clone(),
        worktree_kind: facts.worktree_kind,
        in_worktrees_dir,
        branch: facts.branch.clone(),
        default_branch: effective_default,
        dirty: facts.dirty,
        reasons,
        suggested_worktree,
        message,
    }
}

fn render_message(
    facts: &GuardFacts,
    mode: Mode,
    reasons: &[GuardReason],
    default_branch: Option<&str>,
    suggested_worktree: &str,
) -> String {
    let prefix = match mode {
        Mode::Remind => "warning",
        Mode::Block => "blocked",
    };
    let worktree = facts
        .worktree
        .as_deref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| ".".to_owned());
    let dirty = reasons.contains(&GuardReason::DirtyMainCheckout);
    let on_default = reasons.contains(&GuardReason::MainOnDefaultBranch);
    let summary = match (dirty, on_default, facts.branch.as_deref()) {
        (true, true, Some(branch)) => {
            format!("{worktree} is a dirty main checkout on default branch '{branch}'")
        }
        (true, false, Some(branch)) => {
            format!("{worktree} is a dirty main checkout on branch '{branch}'")
        }
        (true, _, None) => format!("{worktree} is a dirty main checkout (detached HEAD)"),
        (false, true, Some(branch)) => {
            format!("{worktree} is the main checkout on default branch '{branch}'")
        }
        _ => format!("{worktree} is the main checkout"),
    };
    let base_ref = match default_branch {
        Some(default) => format!("origin/{default}"),
        None => "origin/<default>".to_owned(),
    };
    format!(
        "{prefix}: {summary} (outside an isolated linked *.worktrees/ worktree). \
         Create a fresh worktree off {base_ref} under {suggested_worktree}: \
         `git worktree add -b <branch> {suggested_worktree} {base_ref}` \
         (or `{PROGRAM} new <branch>`)"
    )
}

pub fn run(args: &Args, system: &mut impl System) -> Result<Status, Failure> {
    let path = match &args.repository.repository {
        Some(path) => path.clone(),
        None => system.current_dir()?,
    };
    let facts = read::guard_facts(system, &path, args.default_branch.default_branch.as_deref())?;
    let layout = LayoutConfig::load(
        system,
        &LayoutOverrides {
            repos_root: args.repos_root.as_deref(),
            workspaces_root: args.workspaces_root.as_deref(),
            ..LayoutOverrides::default()
        },
    )?;
    let repos_root = layout.repos_root.map(|p| system.real_path(&p).unwrap_or(p));
    let workspaces_root = layout
        .workspaces_root
        .map(|p| system.real_path(&p).unwrap_or(p));
    let report = evaluate_with_roots(
        &facts,
        args.mode,
        repos_root.as_deref(),
        workspaces_root.as_deref(),
    );
    match args.format.effective_format() {
        Format::Json => print_json(system, &report)?,
        Format::Text => {
            if let Some(message) = &report.message {
                system.warn(message);
            }
        }
    }
    if report.triggered && args.mode == Mode::Block {
        Ok(Status::Failed)
    } else {
        Ok(Status::Done)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn main_facts(branch: Option<&str>, default: Option<&str>, dirty: bool) -> GuardFacts {
        GuardFacts {
            worktree: Some(PathBuf::from("/src/app")),
            worktree_kind: WorktreeKind::Main,
            repository_name: Some("app".to_owned()),
            branch: branch.map(str::to_owned),
            default_branch: default.map(str::to_owned),
            dirty,
        }
    }

    #[test]
    fn test_clean_main_on_default_branch_triggers() {
        let report = evaluate(&main_facts(Some("main"), Some("main"), false), Mode::Remind);
        assert!(report.triggered);
        assert_eq!(report.status, GuardStatus::Remind);
        assert_eq!(report.reasons, vec![GuardReason::MainOnDefaultBranch]);
        assert_eq!(
            report.suggested_worktree.as_deref(),
            Some("../app.worktrees/<branch>")
        );
        let msg = report.message.as_deref().expect("message");
        assert!(msg.starts_with("warning: "));
        assert!(msg.contains("origin/main"));
        assert!(msg.contains("../app.worktrees/<branch>"));
    }

    #[test]
    fn test_dirty_main_on_default_branch_blocks_with_both_reasons() {
        let report = evaluate(
            &main_facts(Some("master"), Some("master"), true),
            Mode::Block,
        );
        assert!(report.triggered);
        assert_eq!(report.status, GuardStatus::Blocked);
        assert_eq!(
            report.reasons,
            vec![
                GuardReason::DirtyMainCheckout,
                GuardReason::MainOnDefaultBranch,
            ]
        );
        let msg = report.message.as_deref().expect("message");
        assert!(msg.starts_with("blocked: "));
        assert!(msg.contains("dirty main checkout on default branch 'master'"));
        assert!(msg.contains("origin/master"));
    }

    #[test]
    fn test_dirty_main_on_feature_branch_triggers() {
        let report = evaluate(&main_facts(Some("feat"), Some("main"), true), Mode::Remind);
        assert!(report.triggered);
        assert_eq!(report.reasons, vec![GuardReason::DirtyMainCheckout]);
        let msg = report.message.as_deref().expect("message");
        assert!(msg.contains("dirty main checkout on branch 'feat'"));
        assert!(msg.contains("origin/main"));
    }

    #[test]
    fn test_clean_main_on_feature_branch_is_ok() {
        let report = evaluate(&main_facts(Some("feat"), Some("main"), false), Mode::Block);
        assert!(!report.triggered);
        assert_eq!(report.status, GuardStatus::Ok);
        assert!(report.reasons.is_empty());
        assert!(report.message.is_none());
    }

    #[test]
    fn test_linked_worktree_under_worktrees_dir_is_ok() {
        let facts = GuardFacts {
            worktree: Some(PathBuf::from("/src/app.worktrees/feat")),
            worktree_kind: WorktreeKind::Linked,
            repository_name: Some("app".to_owned()),
            branch: None,
            default_branch: None,
            dirty: false,
        };
        let report = evaluate(&facts, Mode::Block);
        assert!(!report.triggered);
        assert_eq!(report.status, GuardStatus::Ok);
        assert!(report.in_worktrees_dir);
        assert!(report.message.is_none());
    }

    #[test]
    fn test_is_in_worktrees_dir() {
        assert!(is_in_worktrees_dir(Path::new("/src/app.worktrees/feat")));
        assert!(is_in_worktrees_dir(Path::new("/src/app.worktrees/a/b")));
        assert!(!is_in_worktrees_dir(Path::new("/src/app")));
        assert!(!is_in_worktrees_dir(Path::new("/src/app.worktrees")));
    }

    #[test]
    fn test_fallback_default_branch_when_no_origin_head() {
        let report = evaluate(&main_facts(Some("main"), None, false), Mode::Remind);
        assert!(report.triggered);
        assert_eq!(report.reasons, vec![GuardReason::MainOnDefaultBranch]);
        assert_eq!(report.default_branch.as_deref(), Some("main"));
    }
}
