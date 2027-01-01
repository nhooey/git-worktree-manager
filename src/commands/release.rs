//! `release`: unlock a worktree and print its verdict for the next sweep.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::cli::{DefaultBranchArg, Format, FormatArg};
use crate::commands::{Status, append_event, print_json, resolve_target_worktree};
use crate::lock;
use crate::model::Note;
use crate::model::event::EventKind;
use crate::model::ids::{CommandName, ReasonCode, WorktreeAction};
use crate::model::report::SCHEMA;
use crate::read;
use crate::rules;
use crate::system::{Failure, System, args};

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// The worktree to release (positional; alternative to --worktree / --path)
    #[arg(value_name = "worktree", conflicts_with = "worktree_opt")]
    pub worktree_pos: Option<PathBuf>,
    /// The worktree to release (default: the one the command runs in)
    #[arg(
        long = "worktree",
        visible_alias = "path",
        value_name = "path",
        conflicts_with = "worktree_pos"
    )]
    pub worktree_opt: Option<PathBuf>,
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

impl Args {
    /// The resolved target worktree from positional `[worktree]` or
    /// `--worktree` / `--path`.
    pub fn worktree(&self) -> Option<&Path> {
        self.worktree_opt
            .as_deref()
            .or(self.worktree_pos.as_deref())
    }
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
    let Some(resolved) = resolve_target_worktree(
        system,
        args_in.worktree(),
        args_in.default_branch.default_branch.as_deref(),
    )?
    else {
        return Ok(Status::Usage);
    };
    let decision = decide(
        resolved.worktree_facts().lock.as_ref().map(|l| &l.lock),
        args_in.if_claude_agent.as_deref(),
    );
    let target = resolved.target;
    let facts = resolved.facts;
    let worktree = resolved.worktree;

    let (released, previous_reason) = match decision {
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
    match args_in.format.effective_format() {
        Format::Text => system.print(&render(&report))?,
        Format::Json => print_json(system, &report)?,
    }
    Ok(Status::Done)
}
