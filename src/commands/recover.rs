//! `recover`: recreate a deleted branch from its archive in the local backup,
//! or from the tip recorded in the repository's log while the object still
//! exists.

use std::collections::BTreeSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::Serialize;

use crate::archive::{self, At};
use crate::backup;
use crate::cli::{DryRunArg, Format, FormatArg, RepositoryArg};
use crate::commands::{Status, append_event, print_json};
use crate::locate;
use crate::model::Oid;
use crate::model::event::EventKind;
use crate::model::ids::{CommandName, OutcomeKind};
use crate::model::report::SCHEMA;
use crate::names::{self, EVENTS_FILE};
use crate::read;
use crate::rescue;
use crate::system::{Failure, System, args};
use crate::targets::{Source, targets};
use crate::time::{parse_time, to_second};

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// The branch to recreate
    #[arg(value_name = "branch")]
    pub branch: String,
    /// Pick the archive or log entry at this time or archive stamp
    #[arg(long, value_name = "time")]
    pub at: Option<String>,
    #[command(flatten)]
    pub dry_run: DryRunArg,
    #[command(flatten)]
    pub repository: RepositoryArg,
    #[command(flatten)]
    pub format: FormatArg,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub schema: u32,
    pub command: CommandName,
    pub dry_run: bool,
    pub time: Timestamp,
    pub path: PathBuf,
    pub branch: String,
    pub source: String,
    #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    pub oid: Oid,
    pub outcome: OutcomeKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

fn parse_at(text: &str, zone: &jiff::tz::TimeZone) -> Option<At> {
    let stamp = format!("{}x/{text}", backup::ARCHIVE_PREFIX);
    match backup::parse_archive_ref(&stamp) {
        Some(_) => Some(At::Stamp(text.to_owned())),
        None => parse_time(text, zone).map(|time| At::Time(to_second(time))),
    }
}

fn branch_exists(common_dir: &Path, branch: &str) -> Result<bool, Failure> {
    let repo = locate::open(common_dir)
        .map_err(|e| Failure::unreadable(format!("{}: {e}", common_dir.display())))?;
    let name = format!("refs/heads/{branch}");
    repo.try_find_reference(&name)
        .map(|found| found.is_some())
        .map_err(|e| Failure::unreadable(format!("{}: {e}", common_dir.display())))
}

fn commit_exists(system: &impl System, common_dir: &Path, oid: Oid) -> Result<bool, Failure> {
    let spec = format!("{oid}^{{commit}}");
    let done = system.git(
        common_dir,
        &args([OsStr::new("cat-file"), OsStr::new("-e"), OsStr::new(&spec)]),
    )?;
    Ok(done.success())
}

fn create_branch_from_oid(
    system: &mut impl System,
    common_dir: &Path,
    branch: &str,
    oid: Oid,
) -> Result<(), Failure> {
    let reference = format!("refs/heads/{branch}");
    let tip = oid.to_string();
    let null = "0".repeat(40);
    let done = system.git(
        common_dir,
        &args([
            OsStr::new("update-ref"),
            OsStr::new(&reference),
            OsStr::new(&tip),
            OsStr::new(&null),
        ]),
    )?;
    if done.success() {
        Ok(())
    } else {
        Err(Failure::step_failed(format!(
            "git update-ref exited {}: {}",
            done.code,
            done.stderr.trim()
        )))
    }
}

pub fn run(args_in: &Args, system: &mut impl System) -> Result<Status, Failure> {
    let at = match &args_in.at {
        None => None,
        Some(text) => Some(
            parse_at(text, &system.time_zone())
                .ok_or_else(|| Failure::step_failed(format!("--at {text}: not a time")))?,
        ),
    };
    let source = match &args_in.repository.repository {
        Some(path) => Source::Repository(path),
        None => Source::Here,
    };
    let target = targets(system, source, None)?
        .into_iter()
        .next()
        .ok_or_else(|| Failure::unreadable("no repository named"))?;
    let located = read::located(system, &target)?;
    let common_dir = located.common_dir;

    if branch_exists(&common_dir, &args_in.branch)? {
        return Err(Failure::step_failed(format!(
            "the branch {} already exists",
            args_in.branch
        )));
    }

    let repository = locate::open(&common_dir)
        .map_err(|e| Failure::unreadable(format!("{}: {e}", common_dir.display())))?;
    let origin = repository
        .config_snapshot()
        .string("remote.origin.url")
        .map(|url| url.to_string());
    let folder = names::repository_name(&common_dir);
    let backup_path = backup::location(system.environment(), origin.as_deref(), &folder)
        .ok_or_else(|| Failure::unreadable("no HOME for the local backup"))?;
    let archives = backup::read(system, &backup_path, &BTreeSet::new())?.archives;
    let chosen_archive = archive::chosen(&archives, &args_in.branch, at.as_ref());

    let (recovery_source, reference, oid, done) = if let Some(chosen) = chosen_archive {
        let done = match args_in.dry_run.dry_run {
            true => Ok(OutcomeKind::Planned),
            false => archive::restore(system, &common_dir, &backup_path, &args_in.branch, &chosen)
                .map(|()| OutcomeKind::Done),
        };
        (
            "archive".to_owned(),
            Some(chosen.reference),
            chosen.oid,
            done,
        )
    } else {
        let at_time = match &at {
            Some(At::Time(t)) => Some(*t),
            Some(At::Stamp(_)) => None,
            None => None,
        };
        let state = names::state_dir(system.environment(), &common_dir).ok_or_else(|| {
            Failure::unreadable("HOME is unset, so the state folder has no place")
        })?;
        let log_bytes = system
            .read_file(&state.join(EVENTS_FILE))?
            .unwrap_or_default();
        let events = rescue::events(&log_bytes);
        let tips = rescue::log_tips(&events, &args_in.branch, at_time);
        let mut live_tip = None;
        for (_, tip) in tips {
            if commit_exists(system, &common_dir, tip)? {
                live_tip = Some(tip);
                break;
            }
        }
        let oid = live_tip.ok_or_else(|| {
            Failure::step_failed(format!(
                "no archive or live logged commit found for {}",
                args_in.branch
            ))
        })?;
        let done = match args_in.dry_run.dry_run {
            true => Ok(OutcomeKind::Planned),
            false => create_branch_from_oid(system, &common_dir, &args_in.branch, oid)
                .map(|()| OutcomeKind::Done),
        };
        ("log".to_owned(), None, oid, done)
    };

    if matches!(done, Ok(OutcomeKind::Done)) {
        append_event(
            system,
            &common_dir,
            EventKind::Recover {
                branch: args_in.branch.clone(),
                tip: oid,
                source: recovery_source.clone(),
                reference: reference.clone(),
            },
        );
    }

    let report = Report {
        schema: SCHEMA,
        command: CommandName::Recover,
        dry_run: args_in.dry_run.dry_run,
        time: to_second(system.now()),
        path: common_dir,
        branch: args_in.branch.clone(),
        source: recovery_source,
        reference,
        oid,
        outcome: done.as_ref().copied().unwrap_or(OutcomeKind::Failed),
        error: done.as_ref().err().map(|f| f.detail.clone()),
    };

    let from_desc = match &report.reference {
        Some(r) => format!("archive {r}"),
        None => "log".to_owned(),
    };
    let text = match (&done, report.dry_run) {
        (Ok(_), true) => format!(
            "would recover {} at {} from {from_desc}\n",
            report.branch,
            archive::short(report.oid)
        ),
        (Ok(_), false) => format!(
            "recovered {} at {} from {from_desc}\n",
            report.branch,
            archive::short(report.oid)
        ),
        (Err(failure), _) => format!(
            "failed to recover {} at {} from {from_desc}: {failure}\n",
            report.branch,
            archive::short(report.oid)
        ),
    };
    match args_in.format.effective_format() {
        Format::Text => system.print(&text)?,
        Format::Json => print_json(system, &report)?,
    }
    Ok(match done {
        Ok(_) => Status::Done,
        Err(_) => Status::Failed,
    })
}
