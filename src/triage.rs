//! Compact linked-worktree triage view for `status --triage`: omits main
//! worktrees and skipped manifest entries, groups linked worktrees by primary
//! keeping reason (or action), and pairs each with its commit distance against
//! `origin/<default>`.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::model::facts::CommitDistance;
use crate::model::ids::{CommandName, ProblemCode, ReasonCode, WorktreeAction};
use crate::model::report::{LockReport, Report, RepositoryReport, SCHEMA, WorktreeReport};

string_enum! {
    /// Triage bucket for a linked worktree, ordered from most actionable
    /// blocker to ready-to-remove.
    pub enum TriageGroupKind {
        Broken => "broken",
        FolderMissing => "folder-missing",
        ArchiveFailed => "archive-failed",
        Uncommitted => "uncommitted",
        NotLanded => "not-landed",
        KeepPatternFiles => "keep-pattern-files",
        Locked => "locked",
        NotIdle => "not-idle",
        NoDefaultBranch => "no-default-branch",
        Removable => "removable",
        Prunable => "prunable",
        Other => "other",
    }
}

/// Precedence table mapping a kept worktree's failed test reasons to its
/// primary triage group.
const REASON_GROUPS: [(ReasonCode, TriageGroupKind); 9] = [
    (ReasonCode::Broken, TriageGroupKind::Broken),
    (ReasonCode::FolderMissing, TriageGroupKind::FolderMissing),
    (ReasonCode::ArchiveFailed, TriageGroupKind::ArchiveFailed),
    (ReasonCode::Uncommitted, TriageGroupKind::Uncommitted),
    (ReasonCode::NotLanded, TriageGroupKind::NotLanded),
    (
        ReasonCode::KeepPatternFiles,
        TriageGroupKind::KeepPatternFiles,
    ),
    (ReasonCode::Locked, TriageGroupKind::Locked),
    (ReasonCode::NotIdle, TriageGroupKind::NotIdle),
    (
        ReasonCode::NoDefaultBranch,
        TriageGroupKind::NoDefaultBranch,
    ),
];

/// What `status --triage --format json` prints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageReport {
    pub schema: u32,
    pub command: CommandName,
    pub triage: bool,
    pub time: Timestamp,
    pub repositories_scanned: u64,
    pub repositories_skipped: u64,
    pub total_linked: u64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<TriageProblem>,
    pub groups: Vec<TriageGroup>,
}

/// An unreadable repository surfaced in the triage report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageProblem {
    pub repository: PathBuf,
    pub code: ProblemCode,
    pub detail: String,
}

/// One non-empty triage group of linked worktrees.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageGroup {
    pub group: TriageGroupKind,
    pub count: u64,
    pub worktrees: Vec<TriageWorktree>,
}

/// One linked worktree in the triage report.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriageWorktree {
    pub repository: PathBuf,
    pub default_branch: Option<String>,
    pub path: PathBuf,
    pub branch: Option<String>,
    pub action: WorktreeAction,
    pub ahead: Option<u64>,
    pub behind: Option<u64>,
    pub reasons: Vec<ReasonCode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock: Option<LockReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

/// Primary triage group and matching detail for `worktree`.
fn classify(worktree: &WorktreeReport) -> (TriageGroupKind, Option<String>) {
    match worktree.action {
        WorktreeAction::Remove => (TriageGroupKind::Removable, None),
        WorktreeAction::Prune => (TriageGroupKind::Prunable, None),
        WorktreeAction::Keep => REASON_GROUPS
            .iter()
            .find_map(|(code, kind)| {
                worktree
                    .reasons
                    .iter()
                    .find(|note| note.code == *code)
                    .map(|note| (*kind, Some(note.detail.clone())))
            })
            .unwrap_or_else(|| {
                let detail = worktree.reasons.first().map(|note| note.detail.clone());
                (TriageGroupKind::Other, detail)
            }),
    }
}

/// Builds a compact linked-worktree [`TriageReport`] from a dry-run [`Report`]
/// and optional per-worktree commit distances against `origin/<default>`.
pub fn build(report: &Report, distances: &BTreeMap<PathBuf, CommitDistance>) -> TriageReport {
    let mut repositories_scanned = 0u64;
    let mut repositories_skipped = 0u64;
    let mut problems = Vec::new();
    let mut buckets: BTreeMap<usize, Vec<TriageWorktree>> = BTreeMap::new();

    for repo in &report.repositories {
        if let Some(problem) = &repo.problem {
            match problem.code {
                ProblemCode::Skipped => {
                    repositories_skipped += 1;
                    continue;
                }
                ProblemCode::Unreadable => {
                    repositories_scanned += 1;
                    problems.push(TriageProblem {
                        repository: repo.path.clone(),
                        code: problem.code,
                        detail: problem.detail.clone(),
                    });
                    continue;
                }
                ProblemCode::NoDefaultBranch => {}
            }
        }
        repositories_scanned += 1;
        collect_repo(repo, distances, &mut buckets);
    }

    let groups: Vec<TriageGroup> = TriageGroupKind::ALL
        .iter()
        .enumerate()
        .filter_map(|(idx, &kind)| {
            let worktrees = buckets.remove(&idx)?;
            (!worktrees.is_empty()).then_some(TriageGroup {
                group: kind,
                count: worktrees.len() as u64,
                worktrees,
            })
        })
        .collect();
    let total_linked = groups.iter().map(|group| group.count).sum();

    TriageReport {
        schema: SCHEMA,
        command: report.command,
        triage: true,
        time: report.time,
        repositories_scanned,
        repositories_skipped,
        total_linked,
        problems,
        groups,
    }
}

fn collect_repo(
    repo: &RepositoryReport,
    distances: &BTreeMap<PathBuf, CommitDistance>,
    buckets: &mut BTreeMap<usize, Vec<TriageWorktree>>,
) {
    let default_branch = repo.default.as_ref().map(|d| d.branch.clone());
    for wt in repo.worktrees.iter().filter(|w| !w.main) {
        let (group, detail) = classify(wt);
        let group_idx = TriageGroupKind::ALL
            .iter()
            .position(|&candidate| candidate == group)
            .unwrap_or(TriageGroupKind::ALL.len() - 1);
        let distance = distances.get(&wt.path);
        let reasons = wt.reasons.iter().map(|note| note.code).collect();
        buckets.entry(group_idx).or_default().push(TriageWorktree {
            repository: repo.path.clone(),
            default_branch: default_branch.clone(),
            path: wt.path.clone(),
            branch: wt.branch.clone(),
            action: wt.action,
            ahead: distance.map(|d| d.ahead),
            behind: distance.map(|d| d.behind),
            reasons,
            detail,
            lock: wt.lock.clone(),
            bytes: wt.bytes,
        });
    }
}

fn repo_label(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.display().to_string())
}

fn format_distance(ahead: Option<u64>, behind: Option<u64>) -> String {
    match (ahead, behind) {
        (Some(a), Some(b)) => format!("+{a}/-{b}"),
        _ => "-".to_owned(),
    }
}

fn plural<'a>(count: u64, singular: &'a str, plural: &'a str) -> &'a str {
    if count == 1 { singular } else { plural }
}

fn format_note(wt: &TriageWorktree) -> String {
    let reasons = (wt.reasons.len() > 1).then(|| {
        let codes: Vec<&str> = wt.reasons.iter().map(|code| code.as_str()).collect();
        format!("[{}]", codes.join(", "))
    });
    let detail = wt
        .detail
        .as_deref()
        .filter(|text| !text.is_empty())
        .map(|text| format!("({text})"));
    let size = wt.bytes.map(|bytes| format!("{bytes} bytes"));
    [reasons, detail, size]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Renders a [`TriageReport`] as compact aligned plain text.
pub fn render_text(report: &TriageReport) -> String {
    let mut lines = vec![format!(
        "{} triage, {} ({} linked {} across {} {})",
        report.command,
        report.time,
        report.total_linked,
        plural(report.total_linked, "worktree", "worktrees"),
        report.repositories_scanned,
        plural(report.repositories_scanned, "repository", "repositories"),
    )];

    if !report.problems.is_empty() {
        lines.push(String::new());
        lines.push(format!("problems ({})", report.problems.len()));
        for problem in &report.problems {
            lines.push(format!(
                "  {}  {}: {}",
                problem.repository.display(),
                problem.code,
                problem.detail
            ));
        }
    }

    if report.groups.is_empty() {
        lines.push("no linked worktrees".to_owned());
    } else {
        for group in &report.groups {
            lines.push(String::new());
            lines.push(format!("{} ({})", group.group, group.count));
            let rows: Vec<[String; 5]> = group
                .worktrees
                .iter()
                .map(|wt| {
                    [
                        repo_label(&wt.repository),
                        wt.branch.clone().unwrap_or_else(|| "(detached)".to_owned()),
                        format_distance(wt.ahead, wt.behind),
                        wt.path.display().to_string(),
                        format_note(wt),
                    ]
                })
                .collect();
            let widths: [usize; 4] = [0, 1, 2, 3].map(|col| {
                rows.iter()
                    .map(|row| row[col].chars().count())
                    .max()
                    .unwrap_or(0)
            });
            for row in rows {
                let mut line = format!(
                    "  {:<w0$}  {:<w1$}  {:<w2$}  {:<w3$}",
                    row[0],
                    row[1],
                    row[2],
                    row[3],
                    w0 = widths[0],
                    w1 = widths[1],
                    w2 = widths[2],
                    w3 = widths[3],
                );
                if !row[4].is_empty() {
                    line.push_str("  ");
                    line.push_str(&row[4]);
                }
                lines.push(line.trim_end().to_owned());
            }
        }
    }

    lines.join("\n") + "\n"
}

fn md_escape(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

/// Renders a [`TriageReport`] as compact GitHub-Flavored Markdown tables.
pub fn render_markdown(report: &TriageReport) -> String {
    let mut blocks = vec![
        format!("# `{}` triage", report.command),
        format!(
            "Started {}. **{} linked {}** across {} {}.",
            report.time,
            report.total_linked,
            plural(report.total_linked, "worktree", "worktrees"),
            report.repositories_scanned,
            plural(report.repositories_scanned, "repository", "repositories"),
        ),
    ];

    if !report.problems.is_empty() {
        let mut rows = vec![
            "| Repository | Code | Detail |".to_owned(),
            "| --- | --- | --- |".to_owned(),
        ];
        for problem in &report.problems {
            rows.push(format!(
                "| `{}` | `{}` | {} |",
                md_escape(&problem.repository.display().to_string()),
                problem.code,
                md_escape(&problem.detail),
            ));
        }
        blocks.push(format!(
            "## Problems ({})\n\n{}",
            report.problems.len(),
            rows.join("\n")
        ));
    }

    if report.groups.is_empty() {
        blocks.push("No linked worktrees.".to_owned());
    } else {
        for group in &report.groups {
            let mut rows = vec![
                "| Repository | Branch | vs default | Path | Reasons | Detail |".to_owned(),
                "| --- | --- | --- | --- | --- | --- |".to_owned(),
            ];
            for wt in &group.worktrees {
                let branch = wt
                    .branch
                    .as_deref()
                    .map(|b| format!("`{}`", md_escape(b)))
                    .unwrap_or_else(|| "_detached_".to_owned());
                let reasons = if wt.reasons.is_empty() {
                    "—".to_owned()
                } else {
                    wt.reasons
                        .iter()
                        .map(|r| format!("`{r}`"))
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let detail = wt
                    .detail
                    .as_deref()
                    .map(md_escape)
                    .unwrap_or_else(|| "—".to_owned());
                rows.push(format!(
                    "| `{}` | {} | `{}` | `{}` | {} | {} |",
                    md_escape(&repo_label(&wt.repository)),
                    branch,
                    format_distance(wt.ahead, wt.behind),
                    md_escape(&wt.path.display().to_string()),
                    reasons,
                    detail,
                ));
            }
            blocks.push(format!(
                "## `{}` ({})\n\n{}",
                group.group,
                group.count,
                rows.join("\n")
            ));
        }
    }

    blocks.join("\n\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Note;
    use crate::model::Oid;
    use crate::model::ids::{OutcomeKind, RuleId};
    use crate::model::report::{DefaultRef, Totals};

    fn oid(ch: char) -> Oid {
        Oid::from_hex(&ch.to_string().repeat(40)).expect("oid")
    }

    fn sample_wt(
        path: &str,
        branch: Option<&str>,
        main: bool,
        action: WorktreeAction,
        reasons: Vec<(ReasonCode, &str)>,
    ) -> WorktreeReport {
        WorktreeReport {
            path: path.into(),
            branch: branch.map(str::to_owned),
            head: Some(oid('a')),
            main,
            action,
            rule: match action {
                WorktreeAction::Remove => RuleId::WorktreeRemove,
                WorktreeAction::Prune => RuleId::WorktreePrune,
                WorktreeAction::Keep => RuleId::WorktreeKeep,
            },
            outcome: if action == WorktreeAction::Keep {
                OutcomeKind::None
            } else {
                OutcomeKind::Planned
            },
            error: None,
            archive: None,
            tests: Vec::new(),
            reasons: reasons
                .into_iter()
                .map(|(code, detail)| Note::new(code, detail))
                .collect(),
            survives: Vec::new(),
            lock: None,
            attention: Vec::new(),
            bytes: None,
        }
    }

    #[test]
    fn test_triage_omits_main_and_skipped_groups_by_priority_and_includes_distances() {
        let time: Timestamp = "2026-12-28T10:00:00Z".parse().expect("time");
        let report = Report {
            schema: SCHEMA,
            command: CommandName::Status,
            dry_run: true,
            time,
            repositories: vec![
                RepositoryReport {
                    path: "/repos/alpha".into(),
                    common_dir: Some("/repos/alpha/.git".into()),
                    default: Some(DefaultRef {
                        branch: "main".to_owned(),
                        reference: "refs/remotes/origin/main".to_owned(),
                        oid: oid('d'),
                    }),
                    problem: None,
                    worktrees: vec![
                        sample_wt(
                            "/repos/alpha",
                            Some("main"),
                            true,
                            WorktreeAction::Keep,
                            vec![(ReasonCode::MainWorktree, "the main worktree")],
                        ),
                        sample_wt(
                            "/ws/alpha/dirty-feat",
                            Some("dirty-feat"),
                            false,
                            WorktreeAction::Keep,
                            vec![
                                (
                                    ReasonCode::Locked,
                                    "locked: alice since 2026-12-20T09:00:00Z",
                                ),
                                (ReasonCode::NotLanded, "HEAD is not merged"),
                                (ReasonCode::Uncommitted, "2 uncommitted paths: a.txt, b.txt"),
                            ],
                        ),
                        sample_wt(
                            "/ws/alpha/locked-merged",
                            Some("locked-merged"),
                            false,
                            WorktreeAction::Keep,
                            vec![(ReasonCode::Locked, "locked: bob since 2026-12-20T09:00:00Z")],
                        ),
                        sample_wt(
                            "/ws/alpha/ready",
                            Some("ready"),
                            false,
                            WorktreeAction::Remove,
                            vec![],
                        ),
                    ],
                    branches: Vec::new(),
                    backup: None,
                    rescues: Vec::new(),
                    build_output: Vec::new(),
                    totals: Totals::new(),
                },
                RepositoryReport {
                    path: "/repos/uncloned".into(),
                    common_dir: None,
                    default: None,
                    problem: Some(Note::new(ProblemCode::Skipped, "not cloned")),
                    worktrees: Vec::new(),
                    branches: Vec::new(),
                    backup: None,
                    rescues: Vec::new(),
                    build_output: Vec::new(),
                    totals: Totals::new(),
                },
            ],
            totals: Totals::new(),
            backup_note: None,
        };
        let distances = BTreeMap::from([
            (
                PathBuf::from("/ws/alpha/dirty-feat"),
                CommitDistance {
                    ahead: 3,
                    behind: 1,
                },
            ),
            (
                PathBuf::from("/ws/alpha/locked-merged"),
                CommitDistance {
                    ahead: 0,
                    behind: 4,
                },
            ),
            (
                PathBuf::from("/ws/alpha/ready"),
                CommitDistance {
                    ahead: 0,
                    behind: 0,
                },
            ),
        ]);

        let triaged = build(&report, &distances);
        assert_eq!(triaged.repositories_scanned, 1);
        assert_eq!(triaged.repositories_skipped, 1);
        assert_eq!(triaged.total_linked, 3);
        let group_kinds: Vec<TriageGroupKind> = triaged.groups.iter().map(|g| g.group).collect();
        assert_eq!(
            group_kinds,
            vec![
                TriageGroupKind::Uncommitted,
                TriageGroupKind::Locked,
                TriageGroupKind::Removable,
            ]
        );
        assert_eq!(triaged.groups[0].worktrees[0].ahead, Some(3));
        assert_eq!(triaged.groups[0].worktrees[0].behind, Some(1));

        let text = render_text(&triaged);
        assert!(!text.contains("/repos/alpha\n"), "{text}");
        assert!(!text.contains("uncloned"), "{text}");
        assert!(text.contains("uncommitted (1)"), "{text}");
        assert!(text.contains("+3/-1"), "{text}");
        assert!(text.contains("+0/-4"), "{text}");
        assert!(text.contains("locked (1)"), "{text}");
        assert!(text.contains("removable (1)"), "{text}");

        let md = render_markdown(&triaged);
        assert!(md.contains("## `uncommitted` (1)"), "{md}");
        assert!(md.contains("`+3/-1`"), "{md}");
        assert!(!md.contains("uncloned"), "{md}");
    }
}
