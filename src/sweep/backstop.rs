//! Backstop sweep and one-line attention summary for dev-shell entry.
//!
//! Reads `last-sweep.json` in the repository's state folder without scanning
//! git: starts `sweep --unattended` detached when no report exists or it is
//! older than an hour, and formats one line when the last report has items
//! waiting on a person.

use std::path::{Path, PathBuf};

use jiff::{SignedDuration, Timestamp};

use crate::model::ids::AttentionCode;
use crate::model::report::Report;
use crate::names::{LAST_SWEEP_FILE, PROGRAM, repository_name};
use crate::read;
use crate::sweep::{start_unattended, state_dir};
use crate::system::{Failure, System};
use crate::targets::{Source, targets};

/// How old `last-sweep.json` may be before the backstop starts a sweep.
pub const BACKSTOP_AGE: SignedDuration = SignedDuration::from_hours(1);

/// Whether a backstop sweep is due at `now` given the last report's time (if
/// any).
pub fn is_stale(last_time: Option<Timestamp>, now: Timestamp) -> bool {
    match last_time {
        None => true,
        Some(time) => now.duration_since(time) > BACKSTOP_AGE,
    }
}

/// Counts of each attention code across every worktree and branch in `report`,
/// in a stable display order.
fn attention_counts(report: &Report) -> Vec<(AttentionCode, usize)> {
    let order = [
        AttentionCode::LockedLanded,
        AttentionCode::LocalOnlyOld,
        AttentionCode::Uncommitted,
        AttentionCode::Broken,
        AttentionCode::MainOnMergedBranch,
        AttentionCode::MainBehindDefault,
        AttentionCode::Diverged,
        AttentionCode::UpstreamGone,
        AttentionCode::ArchiveFailed,
    ];
    let all: Vec<AttentionCode> = report
        .repositories
        .iter()
        .flat_map(|repo| {
            repo.worktrees
                .iter()
                .flat_map(|w| w.attention.iter().map(|n| n.code))
                .chain(
                    repo.branches
                        .iter()
                        .flat_map(|b| b.attention.iter().map(|n| n.code)),
                )
        })
        .collect();
    order
        .into_iter()
        .filter_map(|code| {
            let count = all.iter().filter(|&&c| c == code).count();
            (count > 0).then_some((code, count))
        })
        .collect()
}

fn describe_count(code: AttentionCode, count: usize) -> String {
    let plural = |singular: &str, plural: &str| {
        if count == 1 {
            format!("{count} {singular}")
        } else {
            format!("{count} {plural}")
        }
    };
    match code {
        AttentionCode::LockedLanded => plural(
            "landed worktree locked over a day",
            "landed worktrees locked over a day",
        ),
        AttentionCode::LocalOnlyOld => plural("local-only branch", "local-only branches"),
        AttentionCode::Uncommitted => plural(
            "worktree with uncommitted changes",
            "worktrees with uncommitted changes",
        ),
        AttentionCode::Broken => plural("broken worktree", "broken worktrees"),
        AttentionCode::MainOnMergedBranch => plural(
            "main checkout on a merged feature branch",
            "main checkouts on merged feature branches",
        ),
        AttentionCode::MainBehindDefault => plural(
            "main checkout behind origin default",
            "main checkouts behind origin default",
        ),
        AttentionCode::Diverged => plural("diverged branch", "diverged branches"),
        AttentionCode::UpstreamGone => {
            plural("branch with upstream gone", "branches with upstream gone")
        }
        AttentionCode::ArchiveFailed => plural("failed archive", "failed archives"),
    }
}

/// One line naming what waits on a person in `report`, or None when nothing
/// does.
pub fn attention_notice(repo_name: &str, report: &Report) -> Option<String> {
    let counts = attention_counts(report);
    if counts.is_empty() {
        return None;
    }
    let summary: Vec<String> = counts
        .into_iter()
        .map(|(code, count)| describe_count(code, count))
        .collect();
    Some(format!(
        "{repo_name}: {}. Run {PROGRAM} status.\n",
        summary.join(", ")
    ))
}

/// Reads and parses `last-sweep.json` for `common_dir`, returning its path and
/// parsed report when valid JSON exists.
fn read_last_sweep(
    system: &impl System,
    common_dir: &Path,
) -> Result<(PathBuf, Option<Report>), Failure> {
    let state = state_dir(system, common_dir)?;
    let last_sweep_path = state.join(LAST_SWEEP_FILE);
    let report = system
        .read_file(&last_sweep_path)?
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    Ok((last_sweep_path, report))
}

/// Reads `last-sweep.json` for `common_dir` and returns the one-line
/// attention notice when anything waits on a person, without scanning git or
/// starting a sweep.
pub fn notice_for_common_dir(
    system: &impl System,
    common_dir: &Path,
) -> Result<Option<String>, Failure> {
    let (_, report) = read_last_sweep(system, common_dir)?;
    let name = repository_name(common_dir);
    Ok(report
        .as_ref()
        .and_then(|parsed| attention_notice(&name, parsed)))
}

/// Resolves one repository target, reads its `last-sweep.json`, prints its
/// one-line attention notice if anything waits on a person, and returns its
/// common git directory.
fn print_notice_for_repository(
    system: &mut impl System,
    repository: Option<&Path>,
) -> Result<PathBuf, Failure> {
    let source = match repository {
        Some(path) => Source::Repository(path),
        None => Source::Here,
    };
    let target = targets(system, source, None)?
        .into_iter()
        .next()
        .ok_or_else(|| Failure::unreadable("no repository target"))?;
    let located = read::located(system, &target)?;

    if let Some(line) = notice_for_common_dir(system, &located.common_dir)? {
        system.print(&line)?;
    }

    Ok(located.common_dir)
}

/// Reads `last-sweep.json` for one repository and prints its one-line
/// attention notice when anything waits on a person, without scanning git or
/// starting a sweep.
pub fn notice(system: &mut impl System, repository: Option<&Path>) -> Result<(), Failure> {
    let _ = print_notice_for_repository(system, repository)?;
    Ok(())
}

/// Starts `sweep --unattended` detached when `last-sweep.json` is absent or
/// older than [`BACKSTOP_AGE`], without printing anything to standard output.
/// Returns `true` when a detached sweep was started.
pub fn trigger_if_stale(system: &mut impl System, common_dir: &Path) -> Result<bool, Failure> {
    let now = system.now();
    let (last_sweep_path, report) = read_last_sweep(system, common_dir)?;

    let last_time = match &report {
        Some(parsed) => Some(parsed.time),
        None => system
            .metadata(&last_sweep_path)?
            .and_then(|meta| meta.modified),
    };

    if is_stale(last_time, now) {
        let folder = read::folder(system, common_dir)?;
        start_unattended(system, &folder)?;
        Ok(true)
    } else {
        Ok(false)
    }
}

/// Runs the backstop check for one repository: prints the one-line attention
/// notice from `last-sweep.json` when anything waits on a person, and starts
/// `sweep --unattended` detached when `last-sweep.json` is absent or older
/// than [`BACKSTOP_AGE`].
pub fn run(system: &mut impl System, repository: Option<&Path>) -> Result<(), Failure> {
    let common_dir = print_notice_for_repository(system, repository)?;
    let _ = trigger_if_stale(system, &common_dir)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    use crate::model::Note;
    use crate::model::Oid;
    use crate::model::ids::{
        BranchAction, BranchState, CommandName, OutcomeKind, RuleId, WorktreeAction,
    };
    use crate::model::report::{BranchReport, RepositoryReport, WorktreeReport};

    use super::*;

    fn ts(text: &str) -> Timestamp {
        text.parse().expect("valid timestamp")
    }

    #[test]
    fn test_is_stale_missing_and_age_boundary() {
        let now = ts("2026-11-19T10:00:00Z");
        assert!(is_stale(None, now));
        assert!(!is_stale(Some(ts("2026-11-19T09:30:00Z")), now));
        assert!(!is_stale(Some(ts("2026-11-19T09:00:00Z")), now));
        assert!(is_stale(Some(ts("2026-11-19T08:59:59Z")), now));
    }

    fn empty_report() -> Report {
        Report {
            schema: 1,
            command: CommandName::Sweep,
            dry_run: true,
            time: ts("2026-11-19T10:00:00Z"),
            repositories: vec![RepositoryReport {
                path: PathBuf::from("/repo"),
                common_dir: Some(PathBuf::from("/repo/.git")),
                default: None,
                problem: None,
                worktrees: Vec::new(),
                branches: Vec::new(),
                backup: None,
                rescues: Vec::new(),
                build_output: Vec::new(),
                totals: BTreeMap::new(),
            }],
            totals: BTreeMap::new(),
            backup_note: None,
        }
    }

    #[test]
    fn test_attention_notice_none_when_clean() {
        assert_eq!(attention_notice("app", &empty_report()), None);
    }

    #[test]
    fn test_attention_notice_formats_counts() {
        let mut report = empty_report();
        let oid = Oid::from_hex(&"a".repeat(40)).expect("oid");
        report.repositories[0].worktrees.push(WorktreeReport {
            path: PathBuf::from("/repo.worktrees/a"),
            branch: Some("a".to_owned()),
            head: Some(oid),
            main: false,
            action: WorktreeAction::Keep,
            rule: RuleId::WorktreeKeep,
            outcome: OutcomeKind::None,
            error: None,
            archive: None,
            tests: Vec::new(),
            reasons: Vec::new(),
            survives: Vec::new(),
            lock: None,
            attention: vec![Note::new(AttentionCode::LockedLanded, "locked 2d")],
            bytes: None,
        });
        report.repositories[0].branches.push(BranchReport {
            name: "old-1".to_owned(),
            tip: oid,
            upstream: None,
            state: BranchState::LocalOnly,
            action: BranchAction::Keep,
            rule: RuleId::BranchLocalOnly,
            outcome: OutcomeKind::None,
            error: None,
            archive: None,
            worktree: None,
            reasons: Vec::new(),
            survives: Vec::new(),
            attention: vec![Note::new(AttentionCode::LocalOnlyOld, "local 10d")],
        });
        report.repositories[0].branches.push(BranchReport {
            name: "old-2".to_owned(),
            tip: oid,
            upstream: None,
            state: BranchState::LocalOnly,
            action: BranchAction::Keep,
            rule: RuleId::BranchLocalOnly,
            outcome: OutcomeKind::None,
            error: None,
            archive: None,
            worktree: None,
            reasons: Vec::new(),
            survives: Vec::new(),
            attention: vec![Note::new(AttentionCode::LocalOnlyOld, "local 12d")],
        });
        assert_eq!(
            attention_notice("app", &report).as_deref(),
            Some(
                "app: 1 landed worktree locked over a day, 2 local-only branches. Run git-worktree-manager status.\n"
            )
        );
    }
}
