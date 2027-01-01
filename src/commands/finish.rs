//! `finish`: one worktree and its branch ended now, without the `idle`
//! test, or the reasons it stays.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::cli::{DefaultBranchArg, DryRunArg, Format, FormatArg};
use crate::commands::{Status, append_event, print_json, warn_unreadable_backup};
use crate::locate::Reach;
use crate::model::event::EventKind;
use crate::model::ids::{CommandName, WorktreeAction};
use crate::model::report::WorktreeReport;
use crate::render;
use crate::report;
use crate::rules;
use crate::sweep::{self, Acting, Finishing, Planned};
use crate::system::{Failure, FileKind, System, args as os_args};
use crate::targets::{Source, Target, targets};
use crate::time::to_second;

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// The worktree (default: the one the command runs in)
    #[arg(value_name = "worktree")]
    pub worktree: Option<PathBuf>,
    /// End it though its work hasn't landed: archive the branch, compare
    /// the archive, then remove and delete
    #[arg(long, requires = "reason")]
    pub abandon: bool,
    /// Why it is abandoned, logged with the archive
    #[arg(long, value_name = "text", requires = "abandon")]
    pub reason: Option<String>,
    /// Commit uncommitted changes before archiving under --abandon
    #[arg(long, requires = "abandon")]
    pub commit_uncommitted: bool,
    #[command(flatten)]
    pub dry_run: DryRunArg,
    #[command(flatten)]
    pub default_branch: DefaultBranchArg,
    #[command(flatten)]
    pub format: FormatArg,
}

/// Stages and commits uncommitted changes in `worktree` before `--abandon`
/// archives it.
fn commit_uncommitted_changes(
    system: &mut impl System,
    worktree: &Path,
    reason: &str,
) -> Result<(), Failure> {
    let status = system.git(
        worktree,
        &os_args([OsStr::new("status"), OsStr::new("--porcelain")]),
    )?;
    if !status.success() {
        return Err(Failure::step_failed(format!(
            "git status exited {}: {}",
            status.code,
            status.stderr.trim()
        )));
    }
    if status.stdout.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(());
    }
    let added = system.git(worktree, &os_args([OsStr::new("add"), OsStr::new("--all")]))?;
    if !added.success() {
        return Err(Failure::step_failed(format!(
            "git add exited {}: {}",
            added.code,
            added.stderr.trim()
        )));
    }
    let message = format!("Abandon: {reason}");
    let committed = system.git(
        worktree,
        &os_args([OsStr::new("commit"), OsStr::new("-m"), OsStr::new(&message)]),
    )?;
    if !committed.success() {
        return Err(Failure::step_failed(format!(
            "git commit exited {}: {}",
            committed.code,
            committed.stderr.trim()
        )));
    }
    Ok(())
}

/// Ends the worktree through the sweep's acting edge, under the sweep's
/// lock, waited for when a sweep holds it, and prints the report; a sweep
/// that came while it held the lock is started detached once it is done.
/// Exits 1 when a step or an archive failed, 3 with the reasons on
/// standard error when the worktree stays, and 2 when the path is no
/// worktree of its repository.
pub fn run(args: &Args, system: &mut impl System) -> Result<Status, Failure> {
    let now = system.now();
    let implicit_current = args.worktree.is_none();
    let requested = match &args.worktree {
        Some(path) => system.real_path(path)?,
        None => system.current_dir()?,
    };
    // A worktree whose folder is gone is found from the repository the
    // command runs in.
    let place = match system.metadata(&requested)?.map(|m| m.kind) {
        Some(FileKind::Dir) => requested.clone(),
        _ => system.current_dir()?,
    };
    let target = targets(
        system,
        Source::Repository(&place),
        args.default_branch.default_branch.as_deref(),
    )?
    .into_iter()
    .next()
    .ok_or_else(|| Failure::unreadable("no repository named"))?;
    let located = crate::read::located(system, &target)?;
    let worktree = match &args.worktree {
        Some(_) => requested.clone(),
        None => located
            .worktree
            .clone()
            .ok_or_else(|| Failure::unreadable("no worktree at the current folder"))?,
    };
    // From here on the repository is named by its own folder, and opened
    // there alone, since the worktree's folder may go while `finish` waits.
    let target = Target {
        path: crate::read::folder(system, &located.common_dir)?,
        reach: Reach::Here,
        ..target
    };
    let dry_run = args.dry_run.dry_run;
    // Acting reads the repository only once it holds the sweep's lock, so
    // no sweep changes it between the read and the steps.
    let locked = match dry_run {
        true => None,
        false => {
            let state = sweep::state_dir(system, &located.common_dir)?;
            let held = sweep::wait_for_lock(system, &state, &target.path)?;
            Some((held, state))
        }
    };
    let mut facts = crate::read::repository(system, &target, false)?;
    warn_unreadable_backup(system, &facts);
    let abandon = args.reason.as_deref().filter(|_| args.abandon);
    if !dry_run {
        let mut reread = false;
        // When invoked with no positional worktree (ending the worktree it runs
        // in), release its lock first so the worker doesn't need two commands.
        if implicit_current
            && let Some(wt) = facts
                .worktrees
                .iter()
                .find(|w| w.path == worktree && !w.main)
            && let Some(lock) = &wt.lock
        {
            let unlocked = system.git(
                &facts.path,
                &os_args([
                    OsStr::new("worktree"),
                    OsStr::new("unlock"),
                    worktree.as_os_str(),
                ]),
            )?;
            if !unlocked.success() {
                return Err(Failure::step_failed(format!(
                    "git worktree unlock exited {}: {}",
                    unlocked.code,
                    unlocked.stderr.trim()
                )));
            }
            append_event(
                system,
                &facts.common_dir,
                EventKind::LockRelease {
                    worktree: worktree.clone(),
                    previous_reason: Some(lock.lock.reason.clone()),
                    by: None,
                },
            );
            reread = true;
        }
        if args.commit_uncommitted
            && let Some(reason) = abandon
            && facts
                .worktrees
                .iter()
                .any(|w| w.path == worktree && !w.main && w.folder)
        {
            commit_uncommitted_changes(system, &worktree, reason)?;
            reread = true;
        }
        if reread {
            facts = crate::read::repository(system, &target, false)?;
        }
    }
    let settings = crate::read::settings(&facts.common_dir)?;
    let Some(plan) = rules::finish(&facts, &settings, now, &worktree, abandon) else {
        system.warn(&format!(
            "{} is no worktree of {}",
            args.worktree.as_deref().unwrap_or(&worktree).display(),
            facts.path.display()
        ));
        return Ok(Status::Usage);
    };
    let plan = rules::prune::keep_unreadable_heads(plan, &facts);
    let planned = Planned {
        head_archives: rules::prune::prune_archives(&plan, &facts, now),
        facts,
        settings,
        plan,
        build_output: Vec::new(),
        rescues: Vec::new(),
        distances: BTreeMap::new(),
        warnings: Vec::new(),
    };
    let outcomes = match locked {
        None => sweep::nothing_done(&planned),
        Some((held, state)) => {
            let acting = Acting {
                target: &target,
                planned: &planned,
                now,
                state: &state,
                build_root: None,
                finishing: Some(Finishing {
                    worktree: &worktree,
                    abandon,
                }),
            };
            let outcomes = sweep::carry_out(system, &acting);
            drop(held);
            // A sweep that found the lock held left `sweep.pending`: it
            // runs now, detached, as the hook starts one.
            let started = sweep::pending(system, &state)
                .then(|| sweep::start_unattended(system, &planned.facts.path));
            if let Some(Err(failure)) = started {
                system.warn(&failure.detail);
            }
            outcomes
        }
    };
    let report = report::run(
        CommandName::Finish,
        dry_run,
        to_second(now),
        vec![report::of(&planned.plan, &outcomes)],
    );
    match args.format.effective_format() {
        Format::Text => system.print(&render::text(&report)),
        Format::Json => print_json(system, &report),
    }?;
    let kept: Vec<&WorktreeReport> = report
        .repositories
        .iter()
        .flat_map(|r| &r.worktrees)
        .filter(|w| w.action == WorktreeAction::Keep)
        .collect();
    let reasons: Vec<String> = kept
        .iter()
        .flat_map(|w| {
            w.reasons
                .iter()
                .map(move |n| format!("{} stays: {}: {}", w.path.display(), n.code, n.detail))
        })
        .collect();
    reasons.iter().for_each(|line| system.warn(line));
    Ok(match (sweep::failed(&report), kept.is_empty()) {
        (true, _) => Status::Failed,
        (false, false) => Status::Kept,
        (false, true) => Status::Done,
    })
}
