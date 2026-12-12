//! `branches`: report-first branch tidying with an explicit `--apply` pass.
//!
//! Reads branch ancestry, squash/rebase landing state, remote copies, worktree
//! checkouts and conflict-free replays through gitoxide and `git`, plans purely
//! with [`crate::rules::branch::plan_tidy`], and when `--apply` is passed
//! archives unlanded commits through the canonical bare-repo archive before
//! deleting any branch.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use clap::ValueEnum;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::archive;
use crate::backup;
use crate::cli::{DefaultBranchArg, ReportFormat, ReportFormatArg, RepositoryArg};
use crate::commands::{Status, print_json};
use crate::locate;
use crate::model::Oid;
use crate::model::event::{Event, EventKind};
use crate::model::facts::{RefFacts, RepositoryFacts};
use crate::model::ids::{CommandName, OutcomeKind};
use crate::model::report::{DefaultRef, SCHEMA};
use crate::names::{self, EVENTS_FILE};
use crate::read;
use crate::rules::branch::{
    self, DEFAULT_KEEP_PATTERNS, LocalBranchInput, MergedKind, RemoteBranchInput, RemoteRelation,
    TidyAction, TidyFlag, TidyInput, TidyPlan,
};
use crate::system::{Failure, System, args as git_args};
use crate::targets::{self, Source};
use crate::time::to_second;

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum ActionFilter {
    /// Delete merged local branches
    DeleteLocal,
    /// Delete merged remote branches
    DeleteRemote,
    /// Rebase conflict-free branches onto the base branch
    Rebase,
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// Specific branch names to select (default: all planned items)
    #[arg(value_name = "branch")]
    pub branches: Vec<String>,
    /// Carry out the selected items (without this, prints the report and changes nothing)
    #[arg(long)]
    pub apply: bool,
    /// Remote used for remote deletion and lease-pushed rebases
    #[arg(long, value_name = "remote", default_value = "origin")]
    pub remote: String,
    /// Branch name glob patterns to keep untouched (repeatable)
    #[arg(long, value_name = "pattern")]
    pub keep: Vec<String>,
    /// Limit to these action kinds (repeatable)
    #[arg(long = "action", value_enum, value_name = "kind")]
    pub actions: Vec<ActionFilter>,
    #[command(flatten)]
    pub repository: RepositoryArg,
    #[command(flatten)]
    pub default_branch: DefaultBranchArg,
    #[command(flatten)]
    pub format: ReportFormatArg,
}

/// One planned or executed action in `branches`'s report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionResult {
    #[serde(flatten)]
    pub action: TidyAction,
    pub outcome: OutcomeKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `branches --format json`'s output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchesReport {
    pub schema: u32,
    pub command: CommandName,
    pub dry_run: bool,
    pub time: Timestamp,
    pub path: PathBuf,
    pub common_dir: PathBuf,
    pub base: DefaultRef,
    pub remote: String,
    pub backup: PathBuf,
    pub actions: Vec<ActionResult>,
    pub flags: Vec<TidyFlag>,
}

pub fn run(args: &Args, system: &mut impl System) -> Result<Status, Failure> {
    let now = system.now();
    let source = match &args.repository.repository {
        Some(path) => Source::Repository(path),
        None => Source::Here,
    };
    let targets = targets::targets(
        system,
        source,
        args.default_branch.default_branch.as_deref(),
    )?;
    let target = targets
        .first()
        .ok_or_else(|| Failure::unreadable("no repository named"))?;
    let facts = read::repository(system, target, false)?;
    let base = resolve_base(
        &facts,
        &args.remote,
        args.default_branch.default_branch.as_deref(),
    )?;
    let keep_patterns: Vec<String> = match args.keep.is_empty() {
        true => DEFAULT_KEEP_PATTERNS
            .iter()
            .map(|p| (*p).to_owned())
            .collect(),
        false => args.keep.clone(),
    };
    let input = gather_input(system, &facts, &base, &args.remote, keep_patterns, now)?;
    let plan = select_plan(branch::plan_tidy(&input), &args.branches, &args.actions);
    let results = match args.apply {
        false => plan
            .actions
            .into_iter()
            .map(|action| ActionResult {
                action,
                outcome: OutcomeKind::Planned,
                error: None,
            })
            .collect(),
        true => apply_actions(system, &facts.common_dir, &facts.backup.path, &plan.actions),
    };
    let failed = results.iter().any(|r| r.outcome == OutcomeKind::Failed);
    let report = BranchesReport {
        schema: SCHEMA,
        command: CommandName::Branches,
        dry_run: !args.apply,
        time: to_second(now),
        path: facts.path,
        common_dir: facts.common_dir,
        base,
        remote: args.remote.clone(),
        backup: facts.backup.path,
        actions: results,
        flags: plan.flags,
    };
    match args.format.format {
        ReportFormat::Json => print_json(system, &report)?,
        ReportFormat::Text => system.print(&render_text(&report))?,
        ReportFormat::Markdown => system.print(&render_markdown(&report))?,
    }
    Ok(match failed {
        true => Status::Failed,
        false => Status::Done,
    })
}

// Pure selection and rendering ----------------------------------------------------

/// Filters `plan` to the selected branch names and action kinds.
pub fn select_plan(plan: TidyPlan, branches: &[String], actions: &[ActionFilter]) -> TidyPlan {
    let matches_branch = |branch: &str, remote: Option<&str>| {
        branches.is_empty()
            || branches.iter().any(|wanted| {
                wanted == branch
                    || remote.is_some_and(|r| wanted.as_str() == format!("{r}/{branch}"))
            })
    };
    let matches_filter = |action: &TidyAction| {
        actions.is_empty()
            || actions.iter().any(|filter| {
                matches!(
                    (filter, action),
                    (ActionFilter::DeleteLocal, TidyAction::DeleteLocal { .. })
                        | (ActionFilter::DeleteRemote, TidyAction::DeleteRemote { .. })
                        | (ActionFilter::Rebase, TidyAction::Rebase { .. })
                )
            })
    };
    TidyPlan {
        actions: plan
            .actions
            .into_iter()
            .filter(|action| {
                let remote = match action {
                    TidyAction::DeleteRemote { remote, .. } => Some(remote.as_str()),
                    TidyAction::DeleteLocal { .. } | TidyAction::Rebase { .. } => None,
                };
                matches_branch(action.branch(), remote) && matches_filter(action)
            })
            .collect(),
        flags: plan
            .flags
            .into_iter()
            .filter(|flag| matches_branch(&flag.branch, None))
            .collect(),
    }
}

fn action_detail(action: &TidyAction) -> String {
    match action {
        TidyAction::DeleteLocal {
            oid,
            merged,
            archive_ref,
            ..
        } => {
            let kind = match merged {
                MergedKind::Ancestor => "merged",
                MergedKind::SquashOrRebase => "squash/rebase merged",
            };
            match archive_ref {
                Some(reference) => {
                    format!("{kind} at {}; archive to {reference}", archive::short(*oid))
                }
                None => format!("{kind} at {}", archive::short(*oid)),
            }
        }
        TidyAction::DeleteRemote {
            remote,
            oid,
            merged,
            archive_ref,
            ..
        } => {
            let kind = match merged {
                MergedKind::Ancestor => "merged",
                MergedKind::SquashOrRebase => "squash/rebase merged",
            };
            match archive_ref {
                Some(reference) => format!(
                    "{kind} on {remote} at {}; archive to {reference}",
                    archive::short(*oid)
                ),
                None => format!("{kind} on {remote} at {}", archive::short(*oid)),
            }
        }
        TidyAction::Rebase {
            old_oid,
            onto_oid,
            new_oid,
            push_remote,
            ..
        } => {
            let base = format!(
                "{} -> {} onto {}",
                archive::short(*old_oid),
                archive::short(*new_oid),
                archive::short(*onto_oid)
            );
            match push_remote {
                Some(remote) => format!("{base}; push --force-with-lease to {remote}"),
                None => base,
            }
        }
    }
}

/// Renders `report` as plain text.
pub fn render_text(report: &BranchesReport) -> String {
    let header = format!(
        "base {} ({}) in {}\n",
        report.base.reference,
        archive::short(report.base.oid),
        report.path.display()
    );
    let actions = report.actions.iter().map(|item| {
        let error = item
            .error
            .as_deref()
            .map(|e| format!(" ({e})"))
            .unwrap_or_default();
        format!(
            "{} {} {}: {}{error}\n",
            item.outcome,
            item.action.kind_name(),
            item.action.branch(),
            action_detail(&item.action)
        )
    });
    let flags = report.flags.iter().map(|flag| {
        format!(
            "flag {} {}: {}\n",
            flag.kind.as_str(),
            flag.branch,
            flag.detail
        )
    });
    let empty = (report.actions.is_empty() && report.flags.is_empty())
        .then(|| "nothing to tidy\n".to_owned());
    std::iter::once(header)
        .chain(actions)
        .chain(flags)
        .chain(empty)
        .collect()
}

/// Renders `report` as GitHub-Flavored Markdown.
pub fn render_markdown(report: &BranchesReport) -> String {
    let mode = if report.dry_run { "dry run" } else { "applied" };
    let header = format!(
        "# Branch tidy ({mode})\n\n- **Repository:** `{}`\n- **Base:** `{}` (`{}`)\n- **Backup:** `{}`\n",
        report.path.display(),
        report.base.reference,
        archive::short(report.base.oid),
        report.backup.display()
    );
    let actions_section = if report.actions.is_empty() {
        String::new()
    } else {
        let rows: String = report
            .actions
            .iter()
            .map(|item| {
                let outcome = match &item.error {
                    Some(err) => format!("{} ({err})", item.outcome),
                    None => item.outcome.to_string(),
                };
                format!(
                    "| `{}` | `{}` | {} | {} |\n",
                    item.action.kind_name(),
                    item.action.branch(),
                    action_detail(&item.action),
                    outcome
                )
            })
            .collect();
        format!(
            "\n## Actions\n\n| Action | Branch | Detail | Outcome |\n| --- | --- | --- | --- |\n{rows}"
        )
    };
    let flags_section = if report.flags.is_empty() {
        String::new()
    } else {
        let rows: String = report
            .flags
            .iter()
            .map(|flag| {
                format!(
                    "| `{}` | `{}` | {} |\n",
                    flag.branch,
                    flag.kind.as_str(),
                    flag.detail
                )
            })
            .collect();
        format!("\n## Needs review\n\n| Branch | Flag | Detail |\n| --- | --- | --- |\n{rows}")
    };
    let empty = if report.actions.is_empty() && report.flags.is_empty() {
        "\nNothing to tidy.\n".to_owned()
    } else {
        String::new()
    };
    format!("{header}{actions_section}{flags_section}{empty}")
}

// Reading edge --------------------------------------------------------------------

fn resolve_base(
    facts: &RepositoryFacts,
    remote: &str,
    explicit: Option<&str>,
) -> Result<DefaultRef, Failure> {
    if let Some(default) = &facts.default {
        return Ok(DefaultRef {
            branch: default.branch.clone(),
            reference: default.reference.clone(),
            oid: default.oid,
        });
    }
    let find_remote = |name: &str| {
        let wanted = format!("refs/remotes/{remote}/{name}");
        facts
            .remote_refs
            .iter()
            .find(|r| r.name == wanted)
            .map(|r| DefaultRef {
                branch: name.to_owned(),
                reference: r.name.clone(),
                oid: r.oid,
            })
    };
    let find_local = |name: &str| {
        facts
            .branches
            .iter()
            .find(|b| b.name == name)
            .map(|b| DefaultRef {
                branch: name.to_owned(),
                reference: format!("refs/heads/{name}"),
                oid: b.tip.oid,
            })
    };
    if let Some(name) = explicit {
        return find_remote(name)
            .or_else(|| find_local(name))
            .ok_or_else(|| {
                Failure::unreadable(format!("default branch {name} not found in repository"))
            });
    }
    ["main", "master"]
        .into_iter()
        .find_map(|name| find_remote(name).or_else(|| find_local(name)))
        .ok_or_else(|| {
            Failure::unreadable("no default branch is known; pass --default-branch <branch>")
        })
}

fn is_ancestor(system: &impl System, git_dir: &Path, a: Oid, b: Oid) -> Result<bool, Failure> {
    let args = git_args([
        "merge-base",
        "--is-ancestor",
        &a.to_string(),
        &b.to_string(),
    ]);
    let done = system.git(git_dir, &args)?;
    match done.code {
        0 => Ok(true),
        1 => Ok(false),
        code => Err(Failure::unreadable(format!(
            "git merge-base --is-ancestor exited {code}: {}",
            done.stderr.trim()
        ))),
    }
}

fn commit_tree_oid(common_dir: &Path, commit: Oid) -> Result<Oid, Failure> {
    let repository = locate::open(common_dir)
        .map_err(|e| Failure::unreadable(format!("{}: {e}", common_dir.display())))?;
    let tree_id = repository
        .find_commit(commit.0)
        .map_err(|e| Failure::unreadable(format!("{commit}: {e}")))?
        .tree_id()
        .map_err(|e| Failure::unreadable(format!("{commit}: {e}")))?
        .detach();
    Ok(Oid(tree_id))
}

fn merge_tree_unchanged(
    system: &impl System,
    git_dir: &Path,
    base: Oid,
    base_tree: Oid,
    tip: Oid,
) -> Result<bool, Failure> {
    let args = git_args([
        "merge-tree",
        "--write-tree",
        &base.to_string(),
        &tip.to_string(),
    ]);
    let done = system.git(git_dir, &args)?;
    match done.code {
        0 => {
            let first_line = String::from_utf8_lossy(&done.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_owned();
            Ok(first_line == base_tree.to_string())
        }
        1 => Ok(false),
        code => Err(Failure::unreadable(format!(
            "git merge-tree --write-tree exited {code}: {}",
            done.stderr.trim()
        ))),
    }
}

fn has_merge_commits(
    system: &impl System,
    git_dir: &Path,
    base: Oid,
    tip: Oid,
) -> Result<bool, Failure> {
    let range = format!("{base}..{tip}");
    let args = git_args(["rev-list", "--merges", "--max-count=1", &range]);
    let done = system.git(git_dir, &args)?;
    if !done.success() {
        return Err(Failure::unreadable(format!(
            "git rev-list --merges exited {}: {}",
            done.code,
            done.stderr.trim()
        )));
    }
    Ok(!String::from_utf8_lossy(&done.stdout).trim().is_empty())
}

fn replay_onto(
    system: &impl System,
    git_dir: &Path,
    branch: &str,
    onto: Oid,
) -> Result<Option<Oid>, Failure> {
    let range = format!("{onto}..refs/heads/{branch}");
    let args = git_args([
        "replay",
        "--ref-action=print",
        "--onto",
        &onto.to_string(),
        &range,
    ]);
    let done = system.git(git_dir, &args)?;
    match done.code {
        0 => {
            let target = format!("refs/heads/{branch}");
            let updated = String::from_utf8_lossy(&done.stdout)
                .lines()
                .find_map(|line| {
                    let mut parts = line.split_whitespace();
                    let (Some("update"), Some(ref_name), Some(oid)) =
                        (parts.next(), parts.next(), parts.next())
                    else {
                        return None;
                    };
                    (ref_name == target).then(|| Oid::from_hex(oid)).flatten()
                });
            Ok(updated)
        }
        1 => Ok(None),
        code => Err(Failure::unreadable(format!(
            "git replay --ref-action=print exited {code}: {}",
            done.stderr.trim()
        ))),
    }
}

fn classify_merged(
    system: &impl System,
    git_dir: &Path,
    base_oid: Oid,
    base_tree: Oid,
    tip: Oid,
    facts_merged: Option<bool>,
    facts_content_landed: Option<bool>,
) -> Result<Option<MergedKind>, Failure> {
    let ancestor = match facts_merged {
        Some(true) => true,
        Some(false) => false,
        None => is_ancestor(system, git_dir, tip, base_oid)?,
    };
    if ancestor {
        return Ok(Some(MergedKind::Ancestor));
    }
    if facts_content_landed == Some(true)
        || merge_tree_unchanged(system, git_dir, base_oid, base_tree, tip)?
    {
        return Ok(Some(MergedKind::SquashOrRebase));
    }
    Ok(None)
}

fn gather_input(
    system: &impl System,
    facts: &RepositoryFacts,
    base: &DefaultRef,
    remote: &str,
    keep_patterns: Vec<String>,
    now: Timestamp,
) -> Result<TidyInput, Failure> {
    let git_dir = &facts.common_dir;
    let base_tree = commit_tree_oid(git_dir, base.oid)?;
    let archived_oids: BTreeSet<Oid> = facts
        .backup
        .archives
        .iter()
        .filter(|a| a.compared == Some(true))
        .map(|a| a.oid)
        .collect();
    let existing_archives: BTreeSet<String> = facts
        .backup
        .archives
        .iter()
        .map(|a| a.reference.clone())
        .collect();
    let checked_out: BTreeMap<&str, PathBuf> = facts
        .worktrees
        .iter()
        .filter(|w| w.folder)
        .filter_map(|w| w.branch.as_deref().map(|b| (b, w.path.clone())))
        .collect();
    let remote_prefix = format!("refs/remotes/{remote}/");
    let remote_tips: BTreeMap<&str, Oid> = facts
        .remote_refs
        .iter()
        .filter_map(|r| r.name.strip_prefix(&remote_prefix).map(|n| (n, r.oid)))
        .collect();

    // First pass: merge status for all local branches.
    let prelim: Vec<(String, Oid, Option<MergedKind>, bool)> = facts
        .branches
        .iter()
        .map(|b| {
            let kept = branch::is_kept_branch(&b.name, &base.branch, &keep_patterns);
            let merged = if kept {
                None
            } else {
                classify_merged(
                    system,
                    git_dir,
                    base.oid,
                    base_tree,
                    b.tip.oid,
                    b.tip.merged,
                    b.content_landed,
                )?
            };
            Ok((b.name.clone(), b.tip.oid, merged, kept))
        })
        .collect::<Result<_, Failure>>()?;

    // Stack ancestry among non-kept unmerged local branches.
    let unmerged_tips: Vec<(&str, Oid)> = prelim
        .iter()
        .filter(|(_, _, merged, kept)| !*kept && merged.is_none())
        .map(|(name, tip, _, _)| (name.as_str(), *tip))
        .collect();
    let unmerged_ancestors: BTreeMap<String, BTreeSet<String>> = unmerged_tips
        .iter()
        .map(|(b_name, b_tip)| {
            let parents: BTreeSet<String> = unmerged_tips
                .iter()
                .filter(|(a_name, _)| a_name != b_name)
                .filter_map(
                    |(a_name, a_tip)| match is_ancestor(system, git_dir, *a_tip, *b_tip) {
                        Ok(true) => Some(Ok((*a_name).to_owned())),
                        Ok(false) => None,
                        Err(e) => Some(Err(e)),
                    },
                )
                .collect::<Result<_, _>>()?;
            Ok(((*b_name).to_owned(), parents))
        })
        .collect::<Result<_, Failure>>()?;

    let stacked_names: BTreeSet<&str> = unmerged_ancestors
        .iter()
        .filter(|(_, parents)| !parents.is_empty())
        .flat_map(|(child, parents)| {
            std::iter::once(child.as_str()).chain(parents.iter().map(String::as_str))
        })
        .collect();

    // Second pass: full LocalBranchInput for each local branch.
    let local: Vec<LocalBranchInput> = facts
        .branches
        .iter()
        .zip(prelim.iter())
        .map(|(b, (_, _, merged, kept))| {
            let worktree = checked_out.get(b.name.as_str()).cloned();
            let upstream_gone = b.upstream.as_ref().is_some_and(|u| u.gone);
            let archived = archived_oids.contains(&b.tip.oid);
            if *kept || merged.is_some() {
                return Ok(LocalBranchInput {
                    name: b.name.clone(),
                    tip: b.tip.oid,
                    merged: *merged,
                    on_base: false,
                    worktree,
                    upstream_gone,
                    remote: RemoteRelation::NoRemote,
                    has_merge_commits: false,
                    replay_tip: None,
                    archived,
                });
            }
            let on_base = is_ancestor(system, git_dir, base.oid, b.tip.oid)?;
            let remote_rel = match remote_tips.get(b.name.as_str()).copied() {
                None => RemoteRelation::NoRemote,
                Some(r_tip) if r_tip == b.tip.oid => RemoteRelation::InSync(r_tip),
                Some(r_tip) => {
                    if is_ancestor(system, git_dir, b.tip.oid, r_tip)? {
                        RemoteRelation::BehindRemote(r_tip)
                    } else if is_ancestor(system, git_dir, r_tip, b.tip.oid)? {
                        RemoteRelation::AheadOfRemote(r_tip)
                    } else {
                        RemoteRelation::Diverged(r_tip)
                    }
                }
            };
            let eligible_for_rebase = !on_base
                && !stacked_names.contains(b.name.as_str())
                && worktree.is_none()
                && !matches!(
                    remote_rel,
                    RemoteRelation::BehindRemote(_) | RemoteRelation::Diverged(_)
                );
            let merges = match eligible_for_rebase {
                true => has_merge_commits(system, git_dir, base.oid, b.tip.oid)?,
                false => false,
            };
            let replay_tip = match eligible_for_rebase && !merges {
                true => replay_onto(system, git_dir, &b.name, base.oid)?,
                false => None,
            };
            Ok(LocalBranchInput {
                name: b.name.clone(),
                tip: b.tip.oid,
                merged: None,
                on_base,
                worktree,
                upstream_gone,
                remote: remote_rel,
                has_merge_commits: merges,
                replay_tip,
                archived,
            })
        })
        .collect::<Result<_, Failure>>()?;

    // Remote branches on `--remote`.
    let remote_branches: Vec<RemoteBranchInput> = remote_tips
        .into_iter()
        .map(|(name, tip)| {
            let kept = branch::is_kept_branch(name, &base.branch, &keep_patterns);
            let merged = if kept {
                None
            } else {
                classify_merged(system, git_dir, base.oid, base_tree, tip, None, None)?
            };
            Ok(RemoteBranchInput {
                name: name.to_owned(),
                tip,
                merged,
                archived: archived_oids.contains(&tip),
            })
        })
        .collect::<Result<_, Failure>>()?;

    Ok(TidyInput {
        base_branch: base.branch.clone(),
        base_ref: base.reference.clone(),
        base_oid: base.oid,
        remote: remote.to_owned(),
        keep_patterns,
        local,
        remote_branches,
        unmerged_ancestors,
        existing_archives,
        now,
    })
}

// Acting edge ---------------------------------------------------------------------

fn current_local_tip(common_dir: &Path, branch: &str) -> Result<Option<Oid>, Failure> {
    let repository = locate::open(common_dir)
        .map_err(|e| Failure::unreadable(format!("{}: {e}", common_dir.display())))?;
    let found = repository
        .try_find_reference(format!("refs/heads/{branch}").as_str())
        .map_err(|e| Failure::unreadable(format!("{}: {e}", common_dir.display())))?;
    found
        .map(|mut r| {
            r.peel_to_id()
                .map(|id| Oid(id.detach()))
                .map_err(|e| Failure::unreadable(format!("{}: {e}", common_dir.display())))
        })
        .transpose()
}

fn log_archive(system: &mut impl System, common_dir: &Path, reference: &RefFacts, reason: &str) {
    let Some(state) = names::state_dir(system.environment(), common_dir) else {
        return;
    };
    let branch = backup::archive_branch(&reference.name)
        .unwrap_or(&reference.name)
        .to_owned();
    let event = Event {
        time: system.now(),
        pid: system.pid(),
        kind: EventKind::Archived {
            branch,
            tip: reference.oid,
            reference: reference.name.clone(),
            reason: Some(reason.to_owned()),
        },
    };
    if let Ok(line) = serde_json::to_string(&event)
        && let Err(failure) =
            system.append(&state.join(EVENTS_FILE), format!("{line}\n").as_bytes())
    {
        system.warn(&format!("could not log archive: {failure}"));
    }
}

/// Archives `oid` at `archive_ref` in the canonical bare backup and verifies
/// it; returns `Err` if writing or verification fails so callers never delete
/// an unarchived branch.
fn archive_before_delete(
    system: &mut impl System,
    common_dir: &Path,
    backup_path: &Path,
    archive_ref: &str,
    oid: Oid,
) -> Result<(), String> {
    let item = RefFacts {
        name: archive_ref.to_owned(),
        oid,
    };
    let report =
        archive::write_and_compare(system, common_dir, backup_path, std::slice::from_ref(&item));
    if report.archived > 0 {
        log_archive(system, common_dir, &item, "branches tidy");
    }
    if report.failed > 0 {
        let detail = report
            .compares
            .first()
            .and_then(|c| c.detail.as_deref())
            .unwrap_or("archive verification failed");
        return Err(format!("archive failed before delete: {detail}"));
    }
    Ok(())
}

fn run_git_act(system: &mut impl System, dir: &Path, args: &[OsString]) -> Result<(), String> {
    match system.git_act(dir, args) {
        Ok(done) if done.success() => Ok(()),
        Ok(done) => {
            let line = done.stderr.lines().next().unwrap_or("").trim();
            Err(format!("git exited {}: {line}", done.code))
        }
        Err(failure) => Err(failure.detail),
    }
}

fn apply_one(
    system: &mut impl System,
    common_dir: &Path,
    backup_path: &Path,
    action: &TidyAction,
) -> ActionResult {
    let outcome = match action {
        TidyAction::DeleteLocal {
            branch,
            oid,
            archive_ref,
            ..
        } => match current_local_tip(common_dir, branch) {
            Ok(Some(current)) if current == *oid => {
                let archived = match archive_ref.as_deref() {
                    Some(reference) => {
                        archive_before_delete(system, common_dir, backup_path, reference, *oid)
                    }
                    None => Ok(()),
                };
                archived.and_then(|()| {
                    run_git_act(
                        system,
                        common_dir,
                        &git_args([
                            "update-ref",
                            "-d",
                            &format!("refs/heads/{branch}"),
                            &oid.to_string(),
                        ]),
                    )
                })
            }
            Ok(_) => Err("branch moved since the report".to_owned()),
            Err(failure) => Err(failure.detail),
        },
        TidyAction::DeleteRemote {
            remote,
            branch,
            oid,
            archive_ref,
            ..
        } => {
            let archived = match archive_ref.as_deref() {
                Some(reference) => {
                    archive_before_delete(system, common_dir, backup_path, reference, *oid)
                }
                None => Ok(()),
            };
            archived.and_then(|()| {
                run_git_act(
                    system,
                    common_dir,
                    &git_args([
                        "push",
                        "--quiet",
                        "--no-verify",
                        &format!("--force-with-lease=refs/heads/{branch}:{oid}"),
                        remote,
                        "--delete",
                        &format!("refs/heads/{branch}"),
                    ]),
                )
            })
        }
        TidyAction::Rebase {
            branch,
            old_oid,
            onto_oid,
            push_remote,
            ..
        } => match current_local_tip(common_dir, branch) {
            Ok(Some(current)) if current == *old_oid => {
                match replay_onto(system, common_dir, branch, *onto_oid) {
                    Ok(Some(replayed)) => run_git_act(
                        system,
                        common_dir,
                        &git_args([
                            "update-ref",
                            "-m",
                            &format!("git-worktree-manager branches: rebase onto {onto_oid}"),
                            &format!("refs/heads/{branch}"),
                            &replayed.to_string(),
                            &old_oid.to_string(),
                        ]),
                    )
                    .and_then(|()| match push_remote.as_deref() {
                        Some(remote) => run_git_act(
                            system,
                            common_dir,
                            &git_args([
                                "push",
                                "--quiet",
                                "--no-verify",
                                &format!("--force-with-lease=refs/heads/{branch}:{old_oid}"),
                                remote,
                                &format!("refs/heads/{branch}:refs/heads/{branch}"),
                            ]),
                        ),
                        None => Ok(()),
                    }),
                    Ok(None) => Err("rebase conflicts".to_owned()),
                    Err(failure) => Err(failure.detail),
                }
            }
            Ok(_) => Err("branch moved since the report".to_owned()),
            Err(failure) => Err(failure.detail),
        },
    };
    match outcome {
        Ok(()) => ActionResult {
            action: action.clone(),
            outcome: OutcomeKind::Done,
            error: None,
        },
        Err(error) => ActionResult {
            action: action.clone(),
            outcome: OutcomeKind::Failed,
            error: Some(error),
        },
    }
}

fn apply_actions(
    system: &mut impl System,
    common_dir: &Path,
    backup_path: &Path,
    actions: &[TidyAction],
) -> Vec<ActionResult> {
    actions
        .iter()
        .map(|action| apply_one(system, common_dir, backup_path, action))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::{Completed, Fake};

    fn oid(ch: char) -> Oid {
        Oid::from_hex(&ch.to_string().repeat(40)).expect("valid oid")
    }

    #[test]
    fn test_merge_tree_unchanged_propagates_unexpected_git_exit_codes() {
        let dir = Path::new("/repo.git");
        let base = oid('a');
        let base_tree = oid('b');
        let tip = oid('c');
        let args = [
            "merge-tree",
            "--write-tree",
            &base.to_string(),
            &tip.to_string(),
        ];

        let conflict = Fake::new(Timestamp::UNIX_EPOCH).with_git(
            dir,
            args,
            Completed {
                code: 1,
                stdout: Vec::new(),
                stderr: "CONFLICT".to_owned(),
            },
        );
        assert!(!merge_tree_unchanged(&conflict, dir, base, base_tree, tip).unwrap());

        for code in [128, 129] {
            let fatal = Fake::new(Timestamp::UNIX_EPOCH).with_git(
                dir,
                args,
                Completed {
                    code,
                    stdout: Vec::new(),
                    stderr: format!("fatal: corrupt object (exit {code})\n"),
                },
            );
            let err = merge_tree_unchanged(&fatal, dir, base, base_tree, tip).unwrap_err();
            assert!(
                err.detail.contains(&format!("exited {code}")),
                "{}",
                err.detail
            );
            assert!(err.detail.contains("corrupt object"), "{}", err.detail);
        }
    }

    #[test]
    fn test_replay_onto_propagates_unexpected_git_exit_codes() {
        let dir = Path::new("/repo.git");
        let onto = oid('a');
        let branch = "feat";
        let range = format!("{onto}..refs/heads/{branch}");
        let args = [
            "replay",
            "--ref-action=print",
            "--onto",
            &onto.to_string(),
            &range,
        ];

        let conflict = Fake::new(Timestamp::UNIX_EPOCH).with_git(
            dir,
            args,
            Completed {
                code: 1,
                stdout: Vec::new(),
                stderr: String::new(),
            },
        );
        assert_eq!(replay_onto(&conflict, dir, branch, onto).unwrap(), None);

        for code in [128, 129] {
            let fatal = Fake::new(Timestamp::UNIX_EPOCH).with_git(
                dir,
                args,
                Completed {
                    code,
                    stdout: Vec::new(),
                    stderr: format!("git: 'replay' is not a git command (exit {code})\n"),
                },
            );
            let err = replay_onto(&fatal, dir, branch, onto).unwrap_err();
            assert!(
                err.detail.contains(&format!("exited {code}")),
                "{}",
                err.detail
            );
            assert!(err.detail.contains("not a git command"), "{}", err.detail);
        }
    }
}
