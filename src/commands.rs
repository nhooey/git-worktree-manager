//! One module per command: its arguments and what it does. Each reads
//! through the system edge, decides with the pure modules, and acts
//! through the system edge again.

pub mod archive;
pub mod branches;
pub mod checkouts;
pub mod claim;
pub mod clean;
pub mod disk;
pub mod env;
pub mod facts;
pub mod finish;
pub mod guard;
pub mod hook;
pub mod new;
pub mod preview;
pub mod provision;
pub mod recover;
pub mod release;
pub mod rules;
pub mod status;
pub mod sweep;

use std::path::Path;

use serde::Serialize;

use crate::environment::Environment;
use crate::model::event::{Event, EventKind};
use crate::model::ids::{CommandName, ErrorCode};
use crate::model::report::{ErrorReport, SCHEMA};
use crate::names::{self, EVENTS_FILE};
use crate::system::{Failure, System};

/// A command's exit status.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    /// Done, or planned under `--dry-run`.
    Done,
    /// A repository couldn't be read, a step failed, an archive failed its
    /// compare, or the command ran outside a repository.
    Failed,
    /// Bad usage.
    Usage,
    /// `finish` or `clean` left its target, with the reasons printed.
    Kept,
}

impl Status {
    pub fn code(self) -> u8 {
        match self {
            Self::Done => 0,
            Self::Failed => 1,
            Self::Usage => 2,
            Self::Kept => 3,
        }
    }
}

/// `value` as the program's JSON on standard output: pretty, with a
/// final newline.
pub fn print_json(system: &mut impl System, value: &impl Serialize) -> Result<(), Failure> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|error| Failure::step_failed(format!("JSON: {error}")))?;
    system.print(&format!("{text}\n"))
}

/// The one path every command's failure takes, before it has a report to
/// print. The failure is said on standard error. Under `--format json` it
/// is also printed on standard output as [`ErrorReport`], except for a
/// command run outside a repository, which prints nothing on standard
/// output in any format.
pub fn failed(
    system: &mut impl System,
    command: CommandName,
    json: bool,
    failure: &Failure,
) -> Status {
    system.warn(&failure.detail);
    if json && failure.code != ErrorCode::NotARepository {
        let report = ErrorReport {
            schema: SCHEMA,
            command,
            error: failure.note(),
        };
        // Standard error already says why; a second failure adds nothing.
        let _ = print_json(system, &report);
    }
    Status::Failed
}

/// Who holds a worktree lock: explicit `--who`, then `$WORKTREE_MANAGER_WHO`,
/// then `$WORKTREES_WHO`, then `$USER`, then `"unknown"`.
pub fn resolve_who(explicit: Option<&str>, environment: &Environment) -> String {
    let non_empty = |value: Option<&str>| {
        value
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    };
    non_empty(explicit)
        .or_else(|| non_empty(environment.var(&names::variable("WHO"))))
        .or_else(|| non_empty(environment.var("WORKTREES_WHO")))
        .or_else(|| non_empty(environment.var("USER")))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Appends one structured event to the repository's `events.jsonl` log; warns
/// on failure without failing the command.
pub fn append_event(system: &mut impl System, common_dir: &Path, kind: EventKind) {
    let Some(state) = names::state_dir(system.environment(), common_dir) else {
        return;
    };
    let log = state.join(EVENTS_FILE);
    let event = Event {
        time: system.now(),
        pid: system.pid(),
        kind,
    };
    match serde_json::to_string(&event) {
        Ok(line) => {
            if let Err(failure) = system.append(&log, format!("{line}\n").as_bytes()) {
                system.warn(&format!("could not log event: {failure}"));
            }
        }
        Err(error) => system.warn(&format!("could not serialise event: {error}")),
    }
}

/// Each command's shortest arguments and its name, which the tests parse.
pub const EXAMPLES: [(&[&str], CommandName); 30] = [
    (&["status"], CommandName::Status),
    (&["sweep", "--dry-run"], CommandName::Sweep),
    (&["new", "fix"], CommandName::New),
    (&["claim"], CommandName::Claim),
    (&["release"], CommandName::Release),
    (&["finish", "wt"], CommandName::Finish),
    (&["recover", "fix"], CommandName::Recover),
    (&["preview", "combo", "fix"], CommandName::Preview),
    (&["branches"], CommandName::Branches),
    (
        &["checkouts", "status", "--catalog", "catalog.json"],
        CommandName::CheckoutsStatus,
    ),
    (
        &["checkouts", "plan", "--catalog", "catalog.json"],
        CommandName::CheckoutsPlan,
    ),
    (
        &[
            "checkouts",
            "apply",
            "--catalog",
            "catalog.json",
            "--dry-run",
        ],
        CommandName::CheckoutsApply,
    ),
    (
        &["checkouts", "verify", "--catalog", "catalog.json"],
        CommandName::CheckoutsVerify,
    ),
    (&["archive", "write"], CommandName::ArchiveWrite),
    (&["archive", "verify"], CommandName::ArchiveVerify),
    (&["archive", "list"], CommandName::ArchiveList),
    (&["archive", "restore", "fix"], CommandName::ArchiveRestore),
    (&["clean", "wt"], CommandName::Clean),
    (&["env"], CommandName::Env),
    (&["provision"], CommandName::Provision),
    (&["disk"], CommandName::Disk),
    (&["rules"], CommandName::Rules),
    (&["facts"], CommandName::Facts),
    (&["guard"], CommandName::Guard),
    (
        &["hook", "reference-transaction", "prepared"],
        CommandName::Hook,
    ),
    (
        &[
            "hook",
            "post-checkout",
            "0000000000000000000000000000000000000000",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "1",
        ],
        CommandName::HookPostCheckout,
    ),
    (
        &["hook", "post-rewrite", "rebase"],
        CommandName::HookPostRewrite,
    ),
    (&["hook", "install"], CommandName::HookInstall),
    (&["hook", "uninstall"], CommandName::HookUninstall),
    (&["hook", "pre-tool-use"], CommandName::HookPreToolUse),
];

#[cfg(test)]
mod tests;
