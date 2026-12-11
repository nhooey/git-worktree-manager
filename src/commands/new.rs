//! `new`: create a linked worktree on a new branch and lock it in one step.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::cli::{DefaultBranchArg, Format, FormatArg, RepositoryArg};
use crate::commands::{Status, append_event, print_json, resolve_who};
use crate::locate::Reach;
use crate::lock;
use crate::model::Note;
use crate::model::event::EventKind;
use crate::model::ids::{AttentionCode, CommandName};
use crate::model::report::SCHEMA;
use crate::read;
use crate::rules::attention;
use crate::system::{Failure, System, args};
use crate::targets::{Source, Target, targets};

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// The new branch name
    #[arg(value_name = "branch")]
    pub branch: String,
    /// Starting commit or ref (default: origin/<default>)
    #[arg(long, value_name = "ref")]
    pub from: Option<String>,
    /// Where to create the worktree (default: <checkout>.worktrees/<branch>)
    #[arg(long, value_name = "dir")]
    pub path: Option<PathBuf>,
    /// Who holds the lock (default: $WORKTREE_MANAGER_WHO, $WORKTREES_WHO, or $USER)
    #[arg(long, value_name = "text")]
    pub who: Option<String>,
    #[command(flatten)]
    pub repository: RepositoryArg,
    #[command(flatten)]
    pub default_branch: DefaultBranchArg,
    #[command(flatten)]
    pub format: FormatArg,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub schema: u32,
    pub command: CommandName,
    pub worktree: PathBuf,
    pub branch: String,
    pub from: String,
    pub reason: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<Note<AttentionCode>>,
}

/// Default worktree folder `<checkout>.worktrees/<branch>`.
pub fn default_path(checkout: &Path, branch: &str) -> PathBuf {
    let mut base = checkout.as_os_str().to_os_string();
    base.push(".worktrees");
    PathBuf::from(base).join(branch)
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
                    "no default branch is known; pass --from <ref> or --default-branch <branch>",
                )
            })?,
    };
    let dir = match &args_in.path {
        Some(path) => path.clone(),
        None => default_path(&facts.path, &args_in.branch),
    };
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
            OsStr::new(&args_in.branch),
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

    append_event(
        system,
        &facts.common_dir,
        EventKind::WorktreeNew {
            worktree: worktree.clone(),
            branch: args_in.branch.clone(),
            from: from.clone(),
            reason: reason.clone(),
        },
    );

    let report = Report {
        schema: SCHEMA,
        command: CommandName::New,
        worktree: worktree.clone(),
        branch: args_in.branch.clone(),
        from,
        reason,
        warnings,
    };
    match args_in.format.format {
        Format::Text => system.print(&format!("{}\n", worktree.display()))?,
        Format::Json => print_json(system, &report)?,
    }
    Ok(Status::Done)
}
