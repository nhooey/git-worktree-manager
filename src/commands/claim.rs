//! `claim`: lock a worktree for the current worker.

use std::ffi::OsStr;
use std::path::PathBuf;

use serde::Serialize;

use crate::cli::{Format, FormatArg};
use crate::commands::{Status, append_event, print_json, resolve_target_worktree, resolve_who};
use crate::lock;
use crate::model::event::EventKind;
use crate::model::ids::CommandName;
use crate::model::report::SCHEMA;
use crate::system::{Failure, System, args};

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// Who holds the lock (default: $WORKTREE_MANAGER_WHO, $WORKTREES_WHO, or $USER)
    #[arg(long, value_name = "text")]
    pub who: Option<String>,
    /// The worktree to claim (default: the one the command runs in)
    #[arg(long, value_name = "path")]
    pub worktree: Option<PathBuf>,
    #[command(flatten)]
    pub format: FormatArg,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub schema: u32,
    pub command: CommandName,
    pub worktree: PathBuf,
    pub reason: String,
    pub already_held: bool,
}

/// What `claim` should do for a worktree given its existing lock (if any).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClaimDecision {
    Lock,
    AlreadyHeld(String),
    RefuseMain,
    RefuseLocked(String),
}

/// Pure decision for `claim`.
pub fn decide(main: bool, existing: Option<&lock::Lock>, who: &str) -> ClaimDecision {
    if main {
        return ClaimDecision::RefuseMain;
    }
    match existing {
        None => ClaimDecision::Lock,
        Some(existing) if lock::is_same_claude_agent(existing, who) => {
            ClaimDecision::AlreadyHeld(existing.reason.clone())
        }
        Some(existing) => ClaimDecision::RefuseLocked(existing.reason.clone()),
    }
}

pub fn run(args_in: &Args, system: &mut impl System) -> Result<Status, Failure> {
    let Some(resolved) = resolve_target_worktree(system, args_in.worktree.as_deref(), None)? else {
        return Ok(Status::Usage);
    };
    let wt = resolved.worktree_facts();
    let worktree = &resolved.worktree;
    let facts = &resolved.facts;

    let who = resolve_who(args_in.who.as_deref(), system.environment());
    let (reason, already_held) = match decide(wt.main, wt.lock.as_ref().map(|l| &l.lock), &who) {
        ClaimDecision::RefuseMain => {
            return Err(Failure::step_failed(format!(
                "{} is the main worktree and cannot be locked",
                worktree.display()
            )));
        }
        ClaimDecision::RefuseLocked(existing) => {
            return Err(Failure::step_failed(format!(
                "{} is already locked: {existing}",
                worktree.display()
            )));
        }
        ClaimDecision::AlreadyHeld(existing) => (existing, true),
        ClaimDecision::Lock => {
            let reason = lock::format_reason(&who, system.now());
            let done = system.git(
                &facts.path,
                &args([
                    OsStr::new("worktree"),
                    OsStr::new("lock"),
                    OsStr::new("--reason"),
                    OsStr::new(&reason),
                    worktree.as_os_str(),
                ]),
            )?;
            if !done.success() {
                return Err(Failure::step_failed(format!(
                    "git worktree lock exited {}: {}",
                    done.code,
                    done.stderr.trim()
                )));
            }
            append_event(
                system,
                &facts.common_dir,
                EventKind::Lock {
                    worktree: worktree.clone(),
                    reason: reason.clone(),
                },
            );
            (reason, false)
        }
    };

    let report = Report {
        schema: SCHEMA,
        command: CommandName::Claim,
        worktree: worktree.clone(),
        reason: reason.clone(),
        already_held,
    };
    match args_in.format.effective_format() {
        Format::Text => {
            let verb = if already_held {
                "claimed (already held)"
            } else {
                "claimed"
            };
            system.print(&format!("{verb} {}: {reason}\n", worktree.display()))?;
        }
        Format::Json => print_json(system, &report)?,
    }
    Ok(Status::Done)
}
