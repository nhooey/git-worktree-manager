//! `release`: unlock a worktree and print its verdict for the next sweep.

use std::ffi::OsStr;
use std::path::PathBuf;

use serde::Serialize;

use crate::cli::{DefaultBranchArg, Format, FormatArg};
use crate::commands::{Status, append_event, print_json};
use crate::locate::Reach;
use crate::lock;
use crate::model::Note;
use crate::model::event::EventKind;
use crate::model::ids::{CommandName, ReasonCode, WorktreeAction};
use crate::model::report::SCHEMA;
use crate::read;
use crate::rules;
use crate::system::{Failure, System, args};
use crate::targets::{Source, Target, targets};

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// The worktree to release (default: the one the command runs in)
    #[arg(long, value_name = "path")]
    pub worktree: Option<PathBuf>,
    /// Release only when the lock is Claude Code's lock for this agent id
    #[arg(long, value_name = "id")]
    pub if_claude_agent: Option<String>,
    /// Who released the lock, recorded in the log
    #[arg(long, value_name = "who")]
    pub by: Option<String>,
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
    pub released: bool,
    pub previous_reason: Option<String>,
    pub action: WorktreeAction,
    pub reasons: Vec<Note<ReasonCode>>,
}

/// What `release` should do with the worktree's lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReleaseDecision {
    AlreadyUnlocked,
    Unlock(String),
    KeptOtherLock(String),
}

/// Pure decision for `release`.
pub fn decide(existing: Option<&lock::Lock>, if_claude_agent: Option<&str>) -> ReleaseDecision {
    let Some(lock) = existing else {
        return ReleaseDecision::AlreadyUnlocked;
    };
    match if_claude_agent {
        Some(agent_id) if !lock::matches_claude_agent_id(lock, agent_id) => {
            ReleaseDecision::KeptOtherLock(lock.reason.clone())
        }
        _ => ReleaseDecision::Unlock(lock.reason.clone()),
    }
}

/// Renders the human-readable release output including the worktree's verdict.
pub fn render(report: &Report) -> String {
    let mut out = String::new();
    if report.released {
        out.push_str(&format!("released {}\n", report.worktree.display()));
    } else if let Some(reason) = &report.previous_reason {
        out.push_str(&format!(
            "left {} locked: {reason}\n",
            report.worktree.display()
        ));
    } else {
        out.push_str(&format!("{} was not locked\n", report.worktree.display()));
    }
    match report.action {
        WorktreeAction::Remove => {
            out.push_str("verdict: removable at the next sweep\n");
        }
        WorktreeAction::Prune => {
            out.push_str("verdict: prunable at the next sweep\n");
        }
        WorktreeAction::Keep => {
            out.push_str("verdict: kept");
            if report.reasons.is_empty() {
                out.push('\n');
            } else {
                let parts: Vec<String> = report
                    .reasons
                    .iter()
                    .map(|note| format!("{}: {}", note.code, note.detail))
                    .collect();
                out.push_str(&format!(" ({})\n", parts.join("; ")));
            }
        }
    }
    out
}

pub fn run(args_in: &Args, system: &mut impl System) -> Result<Status, Failure> {
    let place = match &args_in.worktree {
        Some(path) => system.real_path(path)?,
        None => system.current_dir()?,
    };
    let target = targets(
        system,
        Source::Repository(&place),
        args_in.default_branch.default_branch.as_deref(),
    )?
    .into_iter()
    .next()
    .ok_or_else(|| Failure::unreadable("no repository named"))?;
    let located = read::located(system, &target)?;
    let worktree = match &args_in.worktree {
        Some(_) => place,
        None => located
            .worktree
            .clone()
            .ok_or_else(|| Failure::unreadable("no worktree at the current folder"))?,
    };
    let repo_folder = read::folder(system, &located.common_dir)?;
    let target = Target {
        path: repo_folder,
        reach: Reach::Here,
        ..target
    };
    let facts = read::repository(system, &target, false)?;
    let Some(wt) = facts.worktrees.iter().find(|w| w.path == worktree) else {
        system.warn(&format!(
            "{} is no worktree of {}",
            worktree.display(),
            facts.path.display()
        ));
        return Ok(Status::Usage);
    };

    let (released, previous_reason) = match decide(
        wt.lock.as_ref().map(|l| &l.lock),
        args_in.if_claude_agent.as_deref(),
    ) {
        ReleaseDecision::AlreadyUnlocked => (false, None),
        ReleaseDecision::KeptOtherLock(reason) => (false, Some(reason)),
        ReleaseDecision::Unlock(reason) => {
            let done = system.git(
                &facts.path,
                &args([
                    OsStr::new("worktree"),
                    OsStr::new("unlock"),
                    worktree.as_os_str(),
                ]),
            )?;
            if !done.success() {
                return Err(Failure::step_failed(format!(
                    "git worktree unlock exited {}: {}",
                    done.code,
                    done.stderr.trim()
                )));
            }
            append_event(
                system,
                &facts.common_dir,
                EventKind::LockRelease {
                    worktree: worktree.clone(),
                    previous_reason: Some(reason.clone()),
                    by: args_in.by.clone(),
                },
            );
            (true, Some(reason))
        }
    };

    let updated = if released {
        read::repository(system, &target, false)?
    } else {
        facts
    };
    let settings = read::settings(&updated.common_dir)?;
    let plan = rules::plan(&updated, &settings, system.now());
    let (action, reasons) = plan
        .worktrees
        .iter()
        .find(|w| w.path == worktree)
        .map(|w| (w.action, w.reasons.clone()))
        .unwrap_or((WorktreeAction::Keep, Vec::new()));

    let report = Report {
        schema: SCHEMA,
        command: CommandName::Release,
        worktree,
        released,
        previous_reason,
        action,
        reasons,
    };
    match args_in.format.format {
        Format::Text => system.print(&render(&report))?,
        Format::Json => print_json(system, &report)?,
    }
    Ok(Status::Done)
}
