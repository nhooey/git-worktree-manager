//! The branch rules: the first a branch matches gives its state and
//! action.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::backup;
use crate::model::facts::{BranchFacts, RepositoryFacts};
use crate::model::ids::{BranchAction, BranchState, ReasonCode, RuleId, WorktreeAction};
use crate::model::plan::{BranchPlan, WorktreePlan};
use crate::model::report::Upstream;
use crate::model::settings::Settings;
use crate::model::{Note, Oid};
use crate::rules::{age, attention, survival};

/// One branch, with what its rules read besides it.
#[derive(Clone, Copy, Debug)]
pub struct BranchSubject<'a> {
    pub branch: &'a BranchFacts,
    pub repository: &'a RepositoryFacts,
    pub settings: &'a Settings,
    pub now: Timestamp,
}

/// What a rule does with the branches it matches.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposal {
    /// Kept, with this reason, whatever `finish --abandon` says.
    Keep(ReasonCode),
    /// Kept, with this reason, until it lands or `finish --abandon`
    /// archives it, then deletes it.
    KeepUntilLanded(ReasonCode),
    Delete,
    /// Archived, unless its tip is merged or archived already, then deleted.
    ArchiveThenDelete,
}

impl Disposal {
    pub fn text(self) -> &'static str {
        match self {
            Self::Keep(_) => "keep",
            Self::KeepUntilLanded(_) => "keep; finish --abandon archives, then deletes",
            Self::Delete => "delete",
            Self::ArchiveThenDelete => "archive, then delete",
        }
    }

    /// The reason a kept branch is given.
    pub fn reason(self) -> Option<ReasonCode> {
        match self {
            Self::Keep(code) | Self::KeepUntilLanded(code) => Some(code),
            Self::Delete | Self::ArchiveThenDelete => None,
        }
    }
}

pub struct BranchRule {
    pub id: RuleId,
    pub state: BranchState,
    /// When it matches, in the node's words.
    pub when: &'static str,
    pub disposal: Disposal,
    pub matches: fn(&BranchSubject<'_>) -> bool,
    /// What matched, with its values: a kept branch's reason.
    pub detail: fn(&BranchSubject<'_>) -> String,
}

/// The branch rules, in the order they are tried. The last matches every
/// branch.
pub static BRANCH_RULES: [BranchRule; 9] = [
    BranchRule {
        id: RuleId::BranchDefault,
        state: BranchState::DefaultBranch,
        when: "it is the default branch",
        disposal: Disposal::Keep(ReasonCode::DefaultBranch),
        matches: |s| {
            s.repository
                .default
                .as_ref()
                .is_some_and(|d| d.branch == s.branch.name)
        },
        detail: |s| format!("{} is the default branch", s.branch.name),
    },
    BranchRule {
        id: RuleId::BranchNoDefault,
        state: BranchState::NoDefaultBranch,
        when: "the repository's default branch is unknown",
        disposal: Disposal::Keep(ReasonCode::NoDefaultBranch),
        matches: |s| s.repository.default.is_none(),
        detail: |_| "no default branch is known, so nothing is removed".to_owned(),
    },
    BranchRule {
        id: RuleId::BranchLanded,
        state: BranchState::Landed,
        when: "its tip is merged",
        disposal: Disposal::Delete,
        matches: |s| s.branch.tip.merged == Some(true),
        detail: |s| format!("its tip is merged into {}", default_ref(s)),
    },
    BranchRule {
        id: RuleId::BranchDisposable,
        state: BranchState::Disposable,
        when: "its name matches a disposable pattern",
        disposal: Disposal::ArchiveThenDelete,
        matches: |s| disposable_pattern(s).is_some(),
        detail: |s| {
            format!(
                "it matches the disposable pattern {}",
                disposable_pattern(s).unwrap_or_default()
            )
        },
    },
    BranchRule {
        id: RuleId::BranchContentLanded,
        state: BranchState::ContentLanded,
        when: "its content has landed",
        disposal: Disposal::ArchiveThenDelete,
        matches: |s| s.branch.content_landed == Some(true),
        detail: |s| format!("{} holds every change it made", default_ref(s)),
    },
    BranchRule {
        id: RuleId::BranchUpstreamGone,
        state: BranchState::UpstreamGone,
        when: "its upstream is configured and gone",
        disposal: Disposal::KeepUntilLanded(ReasonCode::UpstreamGone),
        matches: |s| s.branch.upstream.as_ref().is_some_and(|u| u.gone),
        detail: |s| format!("its upstream {} is gone", upstream_ref(s)),
    },
    BranchRule {
        id: RuleId::BranchDiverged,
        state: BranchState::Diverged,
        when: "it is both ahead of and behind its upstream",
        disposal: Disposal::KeepUntilLanded(ReasonCode::Diverged),
        matches: |s| {
            s.branch
                .upstream
                .as_ref()
                .is_some_and(|u| u.ahead > 0 && u.behind > 0)
        },
        detail: |s| {
            let (ahead, behind) = s
                .branch
                .upstream
                .as_ref()
                .map_or((0, 0), |u| (u.ahead, u.behind));
            format!(
                "it is {ahead} ahead of and {behind} behind {}",
                upstream_ref(s)
            )
        },
    },
    BranchRule {
        id: RuleId::BranchInReview,
        state: BranchState::InReview,
        when: "its upstream exists",
        disposal: Disposal::KeepUntilLanded(ReasonCode::InReview),
        matches: |s| s.branch.upstream.as_ref().is_some_and(|u| !u.gone),
        detail: |s| format!("its upstream {} exists", upstream_ref(s)),
    },
    BranchRule {
        id: RuleId::BranchLocalOnly,
        state: BranchState::LocalOnly,
        when: "otherwise",
        disposal: Disposal::KeepUntilLanded(ReasonCode::LocalOnly),
        matches: |_| true,
        detail: |s| {
            format!(
                "it has no upstream, and its tip is {} old",
                age(s.now.duration_since(s.branch.tip.time))
            )
        },
    },
];

fn default_ref<'a>(subject: &BranchSubject<'a>) -> &'a str {
    subject
        .repository
        .default
        .as_ref()
        .map_or("the default branch", |d| d.reference.as_str())
}

fn upstream_ref<'a>(subject: &BranchSubject<'a>) -> &'a str {
    subject
        .branch
        .upstream
        .as_ref()
        .map_or("", |u| u.reference.as_str())
}

/// The first `disposable` pattern the branch's name matches, in git's
/// glob syntax, where `*` matches `/` as `git branch --list` has it.
fn disposable_pattern<'a>(subject: &BranchSubject<'a>) -> Option<&'a str> {
    subject
        .settings
        .disposable
        .iter()
        .map(String::as_str)
        .find(|pattern| {
            gix::glob::wildmatch(
                (*pattern).into(),
                subject.branch.name.as_str().into(),
                gix::glob::wildmatch::Mode::empty(),
            )
        })
}

/// The first rule the branch matches.
pub fn rule(subject: &BranchSubject<'_>) -> &'static BranchRule {
    BRANCH_RULES
        .iter()
        .find(|rule| (rule.matches)(subject))
        .unwrap_or(&BRANCH_RULES[BRANCH_RULES.len() - 1])
}

/// The branch's plan under `rule`, given what the worktree rules decided:
/// a branch checked out in a worktree that stays is kept. `abandon` is
/// `finish --abandon` on the worktree it is checked out in. The archive
/// ref is named later, once every branch that needs one is known.
pub fn plan(
    subject: &BranchSubject<'_>,
    rule: &BranchRule,
    worktrees: &[WorktreePlan],
    abandon: bool,
) -> BranchPlan {
    let branch = subject.branch;
    let checked_out: Vec<&WorktreePlan> = worktrees
        .iter()
        .filter(|w| w.branch.as_deref() == Some(branch.name.as_str()))
        .collect();
    let holder = checked_out
        .iter()
        .find(|w| w.action == WorktreeAction::Keep);
    let disposal = match rule.disposal {
        Disposal::KeepUntilLanded(_) if abandon => Disposal::ArchiveThenDelete,
        disposal => disposal,
    };
    let action = match (disposal.reason(), holder) {
        (None, None) => BranchAction::Delete,
        _ => BranchAction::Keep,
    };
    let held = holder.map(|w| {
        Note::new(
            ReasonCode::CheckedOut,
            format!("checked out in {}, which stays", w.path.display()),
        )
    });
    let kept = disposal
        .reason()
        .map(|code| Note::new(code, (rule.detail)(subject)));
    BranchPlan {
        name: branch.name.clone(),
        tip: branch.tip.oid,
        upstream: branch.upstream.as_ref().map(|u| Upstream {
            reference: u.reference.clone(),
            gone: u.gone,
            ahead: u.ahead,
            behind: u.behind,
        }),
        state: rule.state,
        action,
        rule: rule.id,
        archive: None,
        worktree: holder.or(checked_out.first()).map(|w| w.path.clone()),
        reasons: held.into_iter().chain(kept).collect(),
        survives: survival::survives(&branch.tip, subject.repository),
        attention: attention::branch(subject, rule.state),
    }
}

// Tidying -------------------------------------------------------------------------

/// Default branch name glob patterns kept untouched by `branches`.
pub const DEFAULT_KEEP_PATTERNS: [&str; 3] = ["main", "master", "release/*"];

/// How a branch's changes were found to be in the base branch.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MergedKind {
    /// Its tip commit is a direct ancestor of the base branch.
    Ancestor,
    /// Its changes are already in the base branch's tree (squash or rebase
    /// merge), though its tip commit is not an ancestor of the base.
    SquashOrRebase,
}

/// How a local branch relates to its remote-tracking copy on the push remote.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoteRelation {
    /// No remote-tracking ref exists on the push remote.
    NoRemote,
    /// Local and remote-tracking refs point at the exact same commit.
    InSync(Oid),
    /// Local is strictly ahead of the remote-tracking ref.
    AheadOfRemote(Oid),
    /// Remote-tracking ref is strictly ahead of local.
    BehindRemote(Oid),
    /// Local and remote-tracking refs have diverged.
    Diverged(Oid),
}

/// Pre-read local git facts for one local branch, passed to [`plan_tidy`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LocalBranchInput {
    pub name: String,
    pub tip: Oid,
    pub merged: Option<MergedKind>,
    /// True when the base branch is already an ancestor of `tip`.
    pub on_base: bool,
    /// Worktree path if this branch is currently checked out.
    pub worktree: Option<PathBuf>,
    /// True when the configured upstream is gone.
    pub upstream_gone: bool,
    /// Relationship to `refs/remotes/<remote>/<name>`.
    pub remote: RemoteRelation,
    /// True when `base..tip` contains any merge commits.
    pub has_merge_commits: bool,
    /// Resulting tip if `git replay --onto base base..branch` succeeded without
    /// conflicts.
    pub replay_tip: Option<Oid>,
    /// True when `tip` already has a verified archive in the local backup.
    pub archived: bool,
}

/// Pre-read facts for one remote-tracking branch on the push remote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RemoteBranchInput {
    pub name: String,
    pub tip: Oid,
    pub merged: Option<MergedKind>,
    pub archived: bool,
}

/// All inputs to the pure branch-tidying planner [`plan_tidy`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TidyInput {
    pub base_branch: String,
    pub base_ref: String,
    pub base_oid: Oid,
    pub remote: String,
    pub keep_patterns: Vec<String>,
    pub local: Vec<LocalBranchInput>,
    pub remote_branches: Vec<RemoteBranchInput>,
    /// For each unmerged local branch `b`, the set of other unmerged local
    /// branches `a` whose tip is an ancestor of `b`'s tip.
    pub unmerged_ancestors: BTreeMap<String, BTreeSet<String>>,
    /// Archive refs already present in the backup, for naming unique new
    /// archive refs.
    pub existing_archives: BTreeSet<String>,
    pub now: Timestamp,
}

/// A planned tidying action.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum TidyAction {
    /// Delete a merged local branch, archiving first when squash/rebase merged
    /// and not yet archived.
    DeleteLocal {
        branch: String,
        oid: Oid,
        merged: MergedKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        archive_ref: Option<String>,
    },
    /// Delete a merged remote branch with `--force-with-lease`, archiving
    /// first when squash/rebase merged and not yet archived.
    DeleteRemote {
        remote: String,
        branch: String,
        oid: Oid,
        merged: MergedKind,
        #[serde(skip_serializing_if = "Option::is_none")]
        archive_ref: Option<String>,
    },
    /// Rebase a conflict-free local branch onto the base branch, optionally
    /// force-pushing with a lease when local and remote were in sync.
    Rebase {
        branch: String,
        old_oid: Oid,
        onto_oid: Oid,
        new_oid: Oid,
        #[serde(skip_serializing_if = "Option::is_none")]
        push_remote: Option<String>,
    },
}

impl TidyAction {
    /// The branch name this action operates on.
    pub fn branch(&self) -> &str {
        match self {
            Self::DeleteLocal { branch, .. }
            | Self::DeleteRemote { branch, .. }
            | Self::Rebase { branch, .. } => branch,
        }
    }

    /// The short action name used in text, Markdown and filters.
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::DeleteLocal { .. } => "delete-local",
            Self::DeleteRemote { .. } => "delete-remote",
            Self::Rebase { .. } => "rebase",
        }
    }
}

/// Why a branch was flagged for human review instead of being tidied
/// automatically.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FlagKind {
    Stacked,
    Conflict,
    Diverged,
    BehindRemote,
    CheckedOut,
    HasMergeCommits,
    UpstreamGone,
    AheadOfRemote,
}

impl FlagKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stacked => "stacked",
            Self::Conflict => "conflict",
            Self::Diverged => "diverged",
            Self::BehindRemote => "behind-remote",
            Self::CheckedOut => "checked-out",
            Self::HasMergeCommits => "has-merge-commits",
            Self::UpstreamGone => "upstream-gone",
            Self::AheadOfRemote => "ahead-of-remote",
        }
    }
}

/// A branch flagged for human review.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TidyFlag {
    pub branch: String,
    pub kind: FlagKind,
    pub detail: String,
}

/// The pure output of [`plan_tidy`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TidyPlan {
    pub actions: Vec<TidyAction>,
    pub flags: Vec<TidyFlag>,
}

/// Whether `name` matches any keep pattern or equals the base branch name.
pub fn is_kept_branch(name: &str, base_branch: &str, patterns: &[String]) -> bool {
    name == base_branch
        || patterns.iter().any(|pattern| {
            gix::glob::wildmatch(
                pattern.as_str().into(),
                name.into(),
                gix::glob::wildmatch::Mode::empty(),
            )
        })
}

/// Computes stack descriptions for unmerged branches that participate in a
/// parent/child chain.
fn stack_notes(
    unmerged: &[&LocalBranchInput],
    ancestors: &BTreeMap<String, BTreeSet<String>>,
) -> BTreeMap<String, String> {
    let tips: BTreeMap<&str, Oid> = unmerged
        .iter()
        .map(|branch| (branch.name.as_str(), branch.tip))
        .collect();
    let is_ancestor =
        |a: &str, b: &str| ancestors.get(b).is_some_and(|parents| parents.contains(a));
    unmerged
        .iter()
        .filter_map(|branch| {
            let parents = ancestors.get(&branch.name);
            let near: Vec<&str> = parents
                .into_iter()
                .flat_map(|set| set.iter().map(String::as_str))
                .filter(|parent| {
                    !parents.into_iter().flat_map(|set| set.iter()).any(|other| {
                        other.as_str() != *parent
                            && tips.get(other.as_str()) != tips.get(parent)
                            && is_ancestor(parent, other.as_str())
                    })
                })
                .collect();
            let children = unmerged
                .iter()
                .filter(|other| other.name != branch.name && is_ancestor(&branch.name, &other.name))
                .count();
            let parts: Vec<String> = (!near.is_empty())
                .then(|| format!("on {}", near.join(", ")))
                .into_iter()
                .chain((children > 0).then(|| {
                    let suffix = if children == 1 { "" } else { "es" };
                    format!("{children} branch{suffix} on it")
                }))
                .collect();
            (!parts.is_empty()).then(|| {
                (
                    branch.name.clone(),
                    format!("stacked ({}); restack with a stack tool", parts.join(", ")),
                )
            })
        })
        .collect()
}

/// Classifies one unmerged local branch into an optional rebase action and
/// zero or more review flags.
fn classify_unmerged(
    branch: &LocalBranchInput,
    input: &TidyInput,
    stacks: &BTreeMap<String, String>,
) -> (Option<TidyAction>, Vec<TidyFlag>) {
    let gone = branch.upstream_gone.then(|| TidyFlag {
        branch: branch.name.clone(),
        kind: FlagKind::UpstreamGone,
        detail: "its upstream branch is gone, but it isn't merged".to_owned(),
    });
    let flag = |kind: FlagKind, detail: String| {
        (
            None,
            gone.clone()
                .into_iter()
                .chain([TidyFlag {
                    branch: branch.name.clone(),
                    kind,
                    detail,
                }])
                .collect(),
        )
    };
    if let Some(detail) = stacks.get(&branch.name) {
        return flag(FlagKind::Stacked, detail.clone());
    }
    if branch.on_base {
        return (None, gone.into_iter().collect());
    }
    match branch.remote {
        RemoteRelation::BehindRemote(_) => {
            return flag(
                FlagKind::BehindRemote,
                format!(
                    "{}/{} has commits it lacks; pull first",
                    input.remote, branch.name
                ),
            );
        }
        RemoteRelation::Diverged(_) => {
            return flag(
                FlagKind::Diverged,
                format!(
                    "differs from {}/{}: each has commits the other lacks",
                    input.remote, branch.name
                ),
            );
        }
        RemoteRelation::NoRemote | RemoteRelation::InSync(_) | RemoteRelation::AheadOfRemote(_) => {
        }
    }
    if branch.has_merge_commits {
        return flag(
            FlagKind::HasMergeCommits,
            format!(
                "behind {}, but has merge commits; rebase by hand",
                input.base_ref
            ),
        );
    }
    if let Some(worktree) = &branch.worktree {
        return flag(
            FlagKind::CheckedOut,
            format!(
                "behind {}; checked out in {}, rebase it there",
                input.base_ref,
                worktree.display()
            ),
        );
    }
    let Some(new_oid) = branch.replay_tip else {
        return flag(
            FlagKind::Conflict,
            format!("behind {}; rebasing it conflicts", input.base_ref),
        );
    };
    let (push_remote, ahead_flag) = match branch.remote {
        RemoteRelation::InSync(_) => (Some(input.remote.clone()), None),
        RemoteRelation::AheadOfRemote(_) => (
            None,
            Some(TidyFlag {
                branch: branch.name.clone(),
                kind: FlagKind::AheadOfRemote,
                detail: format!(
                    "has commits not on {}; push it yourself after the rebase",
                    input.remote
                ),
            }),
        ),
        RemoteRelation::NoRemote
        | RemoteRelation::BehindRemote(_)
        | RemoteRelation::Diverged(_) => (None, None),
    };
    (
        Some(TidyAction::Rebase {
            branch: branch.name.clone(),
            old_oid: branch.tip,
            onto_oid: input.base_oid,
            new_oid,
            push_remote,
        }),
        gone.into_iter().chain(ahead_flag).collect(),
    )
}

/// Plans branch tidying purely from pre-read git facts.
pub fn plan_tidy(input: &TidyInput) -> TidyPlan {
    let candidates: Vec<&LocalBranchInput> = input
        .local
        .iter()
        .filter(|b| !is_kept_branch(&b.name, &input.base_branch, &input.keep_patterns))
        .collect();

    let (merged_local, unmerged_local): (Vec<&LocalBranchInput>, Vec<&LocalBranchInput>) =
        candidates.into_iter().partition(|b| b.merged.is_some());

    // 1. Merged local branches
    let (merged_actions, merged_flags): (Vec<Option<TidyAction>>, Vec<Option<TidyFlag>>) =
        merged_local
            .iter()
            .filter_map(|branch| {
                let merged = branch.merged?;
                Some(match &branch.worktree {
                    Some(worktree) => (
                        None,
                        Some(TidyFlag {
                            branch: branch.name.clone(),
                            kind: FlagKind::CheckedOut,
                            detail: format!(
                                "merged into {}, but checked out in {}",
                                input.base_ref,
                                worktree.display()
                            ),
                        }),
                    ),
                    None => {
                        let archive_ref = (merged == MergedKind::SquashOrRebase
                            && !branch.archived)
                            .then(|| backup::archive_ref(&branch.name, input.now));
                        (
                            Some(TidyAction::DeleteLocal {
                                branch: branch.name.clone(),
                                oid: branch.tip,
                                merged,
                                archive_ref,
                            }),
                            None,
                        )
                    }
                })
            })
            .unzip();

    // 2. Unmerged local branches: stack detection, flags, and conflict-free rebases
    let stacks = stack_notes(&unmerged_local, &input.unmerged_ancestors);
    let (rebase_actions, unmerged_flags): (Vec<Option<TidyAction>>, Vec<Vec<TidyFlag>>) =
        unmerged_local
            .iter()
            .map(|branch| classify_unmerged(branch, input, &stacks))
            .unzip();

    // 3. Merged remote branches
    let remote_actions: Vec<TidyAction> = input
        .remote_branches
        .iter()
        .filter(|b| !is_kept_branch(&b.name, &input.base_branch, &input.keep_patterns))
        .filter_map(|b| {
            let merged = b.merged?;
            let archive_ref = (merged == MergedKind::SquashOrRebase && !b.archived)
                .then(|| backup::archive_ref(&b.name, input.now));
            Some(TidyAction::DeleteRemote {
                remote: input.remote.clone(),
                branch: b.name.clone(),
                oid: b.tip,
                merged,
                archive_ref,
            })
        })
        .collect();

    let raw_actions: Vec<TidyAction> = merged_actions
        .into_iter()
        .flatten()
        .chain(rebase_actions.into_iter().flatten())
        .chain(remote_actions)
        .collect();

    let flags: Vec<TidyFlag> = merged_flags
        .into_iter()
        .flatten()
        .chain(unmerged_flags.into_iter().flatten())
        .collect();

    // Deduplicate all planned archive refs against existing backup refs and each other.
    let wanted_archives: Vec<String> = raw_actions
        .iter()
        .filter_map(|action| match action {
            TidyAction::DeleteLocal { archive_ref, .. }
            | TidyAction::DeleteRemote { archive_ref, .. } => archive_ref.clone(),
            TidyAction::Rebase { .. } => None,
        })
        .collect();
    let unique_archives = backup::unique_refs(&wanted_archives, &input.existing_archives);
    let actions: Vec<TidyAction> = raw_actions
        .into_iter()
        .scan(unique_archives.into_iter(), |names, action| {
            Some(match action {
                TidyAction::DeleteLocal {
                    branch,
                    oid,
                    merged,
                    archive_ref: Some(_),
                } => TidyAction::DeleteLocal {
                    branch,
                    oid,
                    merged,
                    archive_ref: names.next(),
                },
                TidyAction::DeleteRemote {
                    remote,
                    branch,
                    oid,
                    merged,
                    archive_ref: Some(_),
                } => TidyAction::DeleteRemote {
                    remote,
                    branch,
                    oid,
                    merged,
                    archive_ref: names.next(),
                },
                other => other,
            })
        })
        .collect();

    TidyPlan { actions, flags }
}

#[cfg(test)]
mod tidy_tests {
    use super::*;

    fn oid(ch: char) -> Oid {
        Oid::from_hex(&ch.to_string().repeat(40)).expect("oid")
    }

    fn time() -> Timestamp {
        "2026-11-19T09:12:00Z".parse().expect("time")
    }

    fn local(name: &str, tip: Oid) -> LocalBranchInput {
        LocalBranchInput {
            name: name.to_owned(),
            tip,
            merged: None,
            on_base: false,
            worktree: None,
            upstream_gone: false,
            remote: RemoteRelation::NoRemote,
            has_merge_commits: false,
            replay_tip: None,
            archived: false,
        }
    }

    #[test]
    fn test_plan_tidy_classifies_merges_rebases_stacks_and_flags() {
        let input = TidyInput {
            base_branch: "main".to_owned(),
            base_ref: "refs/remotes/origin/main".to_owned(),
            base_oid: oid('0'),
            remote: "origin".to_owned(),
            keep_patterns: DEFAULT_KEEP_PATTERNS
                .iter()
                .map(|p| (*p).to_owned())
                .collect(),
            local: vec![
                LocalBranchInput {
                    merged: Some(MergedKind::Ancestor),
                    ..local("merged-direct", oid('1'))
                },
                LocalBranchInput {
                    merged: Some(MergedKind::SquashOrRebase),
                    ..local("merged-squash", oid('2'))
                },
                LocalBranchInput {
                    merged: Some(MergedKind::Ancestor),
                    worktree: Some(PathBuf::from("/wt/checked")),
                    ..local("merged-checked-out", oid('3'))
                },
                LocalBranchInput {
                    remote: RemoteRelation::InSync(oid('4')),
                    replay_tip: Some(oid('a')),
                    ..local("clean-rebase", oid('4'))
                },
                LocalBranchInput {
                    replay_tip: None,
                    ..local("conflict-branch", oid('5'))
                },
                LocalBranchInput {
                    remote: RemoteRelation::Diverged(oid('b')),
                    ..local("diverged-branch", oid('6'))
                },
                local("stack-base", oid('7')),
                local("stack-top", oid('8')),
                LocalBranchInput {
                    merged: Some(MergedKind::Ancestor),
                    ..local("release/1.0", oid('9'))
                },
            ],
            remote_branches: vec![RemoteBranchInput {
                name: "merged-squash".to_owned(),
                tip: oid('2'),
                merged: Some(MergedKind::SquashOrRebase),
                archived: false,
            }],
            unmerged_ancestors: BTreeMap::from([(
                "stack-top".to_owned(),
                BTreeSet::from(["stack-base".to_owned()]),
            )]),
            existing_archives: BTreeSet::new(),
            now: time(),
        };

        let plan = plan_tidy(&input);
        assert_eq!(
            plan.actions,
            vec![
                TidyAction::DeleteLocal {
                    branch: "merged-direct".to_owned(),
                    oid: oid('1'),
                    merged: MergedKind::Ancestor,
                    archive_ref: None,
                },
                TidyAction::DeleteLocal {
                    branch: "merged-squash".to_owned(),
                    oid: oid('2'),
                    merged: MergedKind::SquashOrRebase,
                    archive_ref: Some("refs/archive/merged-squash/2026-11-19T091200Z".to_owned()),
                },
                TidyAction::Rebase {
                    branch: "clean-rebase".to_owned(),
                    old_oid: oid('4'),
                    onto_oid: oid('0'),
                    new_oid: oid('a'),
                    push_remote: Some("origin".to_owned()),
                },
                TidyAction::DeleteRemote {
                    remote: "origin".to_owned(),
                    branch: "merged-squash".to_owned(),
                    oid: oid('2'),
                    merged: MergedKind::SquashOrRebase,
                    archive_ref: Some("refs/archive/merged-squash/2026-11-19T091200Z-2".to_owned()),
                },
            ]
        );
        let flag_pairs: Vec<(&str, FlagKind)> = plan
            .flags
            .iter()
            .map(|f| (f.branch.as_str(), f.kind))
            .collect();
        assert_eq!(
            flag_pairs,
            vec![
                ("merged-checked-out", FlagKind::CheckedOut),
                ("conflict-branch", FlagKind::Conflict),
                ("diverged-branch", FlagKind::Diverged),
                ("stack-base", FlagKind::Stacked),
                ("stack-top", FlagKind::Stacked),
            ]
        );
    }
}
