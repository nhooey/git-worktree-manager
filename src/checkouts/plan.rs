//! Pure dependency-graph planner compiling [`DiffResult`] deltas into a
//! topologically ordered DAG of typed checkout operations with explicit
//! preconditions and postconditions.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::catalog::RepoId;
use super::diff::{DeltaKind, DiffResult};
use super::observe::{ObservedCheckout, ObservedCheckouts};
use crate::backup;

/// Options controlling plan generation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlanOptions {
    /// Backup root (`~/backups/git-archive`) for retiring checkouts.
    pub backup_root: Option<PathBuf>,
    /// Whether to remove an archived/absent checkout after bare-repo archiving
    /// succeeds (only allowed when the checkout has no dirty/untracked/stash
    /// state).
    pub confirm_retire: bool,
    /// Optional `~/code` symlink path to swap atomically after moves.
    pub code_symlink: Option<PathBuf>,
    /// Target path for the `~/code` symlink swap.
    pub code_target: Option<PathBuf>,
}

/// Unique operation identifier inside a [`CheckoutPlan`].
pub type OpId = String;

/// One local-state directory to quarantine before or after a move.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuarantineEntry {
    pub original: String,
    pub quarantine: String,
}

/// Checkable precondition or postcondition attached to a planned operation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Condition {
    PathExists {
        path: PathBuf,
    },
    PathAbsent {
        path: PathBuf,
    },
    NoActiveGitLocks {
        checkout: PathBuf,
    },
    SameFilesystem {
        source: PathBuf,
        destination: PathBuf,
    },
    OriginUrlEquals {
        checkout: PathBuf,
        url: String,
    },
    SymlinkPointsTo {
        link: PathBuf,
        target: PathBuf,
    },
    WorktreesValid {
        checkout: PathBuf,
    },
    HooksPathEquals {
        checkout: PathBuf,
        path: PathBuf,
    },
    LocalStateQuarantined {
        checkout: PathBuf,
        entries: Vec<String>,
    },
    WorkspaceTrusted {
        paths: Vec<PathBuf>,
    },
    ArchivedInBackup {
        checkout: PathBuf,
        backup: PathBuf,
    },
    CodeDirSafeToSwap {
        path: PathBuf,
    },
}

/// Typed mutable-checkout operation in the dependency graph.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum OpKind {
    Clone {
        id: RepoId,
        clone_url: String,
        destination: PathBuf,
        default_branch: String,
    },
    MoveCheckout {
        id: RepoId,
        source: PathBuf,
        destination: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        case_only_temp: Option<PathBuf>,
    },
    MoveWorktrees {
        id: RepoId,
        source: PathBuf,
        destination: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        case_only_temp: Option<PathBuf>,
    },
    QuarantineLocalState {
        id: RepoId,
        checkout_path: PathBuf,
        entries: Vec<QuarantineEntry>,
        has_envrc: bool,
    },
    RewriteHooksPath {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<RepoId>,
        checkout_path: PathBuf,
        old_path: PathBuf,
        new_path: PathBuf,
    },
    RepairWorktrees {
        id: RepoId,
        checkout_path: PathBuf,
        worktree_paths: Vec<PathBuf>,
    },
    LeaveCompatSymlink {
        id: RepoId,
        link_path: PathBuf,
        target_path: PathBuf,
    },
    SetOriginUrl {
        id: RepoId,
        checkout_path: PathBuf,
        #[serde(skip_serializing_if = "Option::is_none")]
        old_url: Option<String>,
        new_url: String,
    },
    RegisterWorkspaceTrust {
        id: RepoId,
        checkout_path: PathBuf,
        worktrees_path: PathBuf,
    },
    ArchiveCheckout {
        id: RepoId,
        checkout_path: PathBuf,
        backup_path: PathBuf,
        remove_after_archive: bool,
    },
    SwapCodeSymlink {
        link_path: PathBuf,
        target_path: PathBuf,
    },
}

/// One node in the planned operation DAG.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlannedOp {
    pub id: OpId,
    pub depends_on: Vec<OpId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_id: Option<RepoId>,
    pub kind: OpKind,
    pub preconditions: Vec<Condition>,
    pub postconditions: Vec<Condition>,
}

/// Complete topologically ordered checkout reconciliation plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutPlan {
    pub operations: Vec<PlannedOp>,
    pub skipped_conflicts: usize,
}

impl CheckoutPlan {
    pub fn is_empty(&self) -> bool {
        self.operations.is_empty()
    }
}

/// Sibling `<repo>.worktrees` path for a checkout at `path`.
pub fn sibling_worktrees_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|n| format!("{}.worktrees", n.to_string_lossy()))
        .unwrap_or_else(|| ".worktrees".to_owned());
    match path.parent() {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

fn case_rename_temp_path(source: &Path) -> PathBuf {
    let name = source
        .file_name()
        .map(|n| format!(".{}.case-rename-tmp", n.to_string_lossy()))
        .unwrap_or_else(|| ".case-rename-tmp".to_owned());
    match source.parent() {
        Some(parent) => parent.join(name),
        None => PathBuf::from(name),
    }
}

/// Compiles `diff` and `observed` into a topologically ordered [`CheckoutPlan`].
pub fn plan(
    diff: &DiffResult,
    observed: &ObservedCheckouts,
    options: &PlanOptions,
) -> CheckoutPlan {
    let observed_by_path: BTreeMap<&Path, &ObservedCheckout> = observed
        .checkouts
        .iter()
        .map(|checkout| (checkout.path.as_path(), checkout))
        .collect();

    let mut ops: Vec<PlannedOp> = Vec::new();
    // Track planned checkout moves for cross-repo `core.hooksPath` rewrites.
    // Maps old checkout path -> (new checkout path, move op id).
    let mut moved_paths: BTreeMap<PathBuf, (PathBuf, OpId)> = BTreeMap::new();
    // Track each checkout's repo id (if managed) and final path + move op id.
    let mut final_checkout_info: Vec<(Option<RepoId>, PathBuf, Option<OpId>, &ObservedCheckout)> =
        Vec::new();

    for delta in &diff.deltas {
        match delta.kind {
            DeltaKind::Missing => {
                let (Some(id), Some(dest), Some(clone_url), Some(default_branch)) = (
                    delta.id.clone(),
                    delta.canonical_path.clone(),
                    delta.desired_clone_url.clone(),
                    delta.default_branch.clone(),
                ) else {
                    continue;
                };
                let clone_op_id = format!("clone:{id}");
                let worktrees_path = sibling_worktrees_path(&dest);
                ops.push(PlannedOp {
                    id: clone_op_id.clone(),
                    depends_on: vec![],
                    repo_id: Some(id.clone()),
                    kind: OpKind::Clone {
                        id: id.clone(),
                        clone_url,
                        destination: dest.clone(),
                        default_branch,
                    },
                    preconditions: vec![Condition::PathAbsent { path: dest.clone() }],
                    postconditions: vec![Condition::PathExists { path: dest.clone() }],
                });
                ops.push(PlannedOp {
                    id: format!("trust:{id}"),
                    depends_on: vec![clone_op_id],
                    repo_id: Some(id.clone()),
                    kind: OpKind::RegisterWorkspaceTrust {
                        id,
                        checkout_path: dest.clone(),
                        worktrees_path: worktrees_path.clone(),
                    },
                    preconditions: vec![Condition::PathExists { path: dest.clone() }],
                    postconditions: vec![Condition::WorkspaceTrusted {
                        paths: vec![dest, worktrees_path],
                    }],
                });
            }
            DeltaKind::Misplaced => {
                let (Some(id), Some(source), Some(dest)) = (
                    delta.id.clone(),
                    delta.observed_path.clone(),
                    delta.canonical_path.clone(),
                ) else {
                    continue;
                };
                let obs = observed_by_path.get(source.as_path()).copied();
                let move_op_id = format!("move:{id}");
                let case_only_temp = delta
                    .case_only_rename
                    .then(|| case_rename_temp_path(&source));

                let mut move_pre = vec![
                    Condition::PathExists {
                        path: source.clone(),
                    },
                    Condition::NoActiveGitLocks {
                        checkout: source.clone(),
                    },
                    Condition::SameFilesystem {
                        source: source.clone(),
                        destination: dest.clone(),
                    },
                ];
                if case_only_temp.is_none() {
                    move_pre.push(Condition::PathAbsent { path: dest.clone() });
                }

                ops.push(PlannedOp {
                    id: move_op_id.clone(),
                    depends_on: vec![],
                    repo_id: Some(id.clone()),
                    kind: OpKind::MoveCheckout {
                        id: id.clone(),
                        source: source.clone(),
                        destination: dest.clone(),
                        case_only_temp: case_only_temp.clone(),
                    },
                    preconditions: move_pre,
                    postconditions: vec![Condition::PathExists { path: dest.clone() }],
                });
                moved_paths.insert(source.clone(), (dest.clone(), move_op_id.clone()));

                let src_wt = sibling_worktrees_path(&source);
                let dst_wt = sibling_worktrees_path(&dest);
                let has_sibling_worktrees = obs
                    .map(|c| c.worktrees.iter().any(|wt| wt.starts_with(&src_wt)))
                    .unwrap_or(false);

                let mut repair_deps = vec![move_op_id.clone()];
                if has_sibling_worktrees {
                    let wt_op_id = format!("move-worktrees:{id}");
                    let wt_temp = delta
                        .case_only_rename
                        .then(|| case_rename_temp_path(&src_wt));
                    let mut wt_pre = vec![
                        Condition::PathExists {
                            path: src_wt.clone(),
                        },
                        Condition::SameFilesystem {
                            source: src_wt.clone(),
                            destination: dst_wt.clone(),
                        },
                    ];
                    if wt_temp.is_none() {
                        wt_pre.push(Condition::PathAbsent {
                            path: dst_wt.clone(),
                        });
                    }
                    ops.push(PlannedOp {
                        id: wt_op_id.clone(),
                        depends_on: vec![move_op_id.clone()],
                        repo_id: Some(id.clone()),
                        kind: OpKind::MoveWorktrees {
                            id: id.clone(),
                            source: src_wt.clone(),
                            destination: dst_wt.clone(),
                            case_only_temp: wt_temp,
                        },
                        preconditions: wt_pre,
                        postconditions: vec![Condition::PathExists {
                            path: dst_wt.clone(),
                        }],
                    });
                    repair_deps.push(wt_op_id);
                }

                if let Some(checkout) = obs
                    && !checkout.worktrees.is_empty()
                {
                    let relocated_worktrees: Vec<PathBuf> = checkout
                        .worktrees
                        .iter()
                        .map(|wt| match wt.strip_prefix(&src_wt) {
                            Ok(rel) if has_sibling_worktrees => dst_wt.join(rel),
                            _ => wt.clone(),
                        })
                        .collect();
                    ops.push(PlannedOp {
                        id: format!("repair-worktrees:{id}"),
                        depends_on: repair_deps,
                        repo_id: Some(id.clone()),
                        kind: OpKind::RepairWorktrees {
                            id: id.clone(),
                            checkout_path: dest.clone(),
                            worktree_paths: relocated_worktrees,
                        },
                        preconditions: vec![Condition::PathExists { path: dest.clone() }],
                        postconditions: vec![Condition::WorktreesValid {
                            checkout: dest.clone(),
                        }],
                    });
                }

                if let Some(checkout) = obs {
                    let mut quarantine_entries = Vec::new();
                    if checkout.has_idea_dir {
                        quarantine_entries.push(QuarantineEntry {
                            original: ".idea".to_owned(),
                            quarantine: ".idea.pre-move".to_owned(),
                        });
                    }
                    if checkout.has_direnv_dir {
                        quarantine_entries.push(QuarantineEntry {
                            original: ".direnv".to_owned(),
                            quarantine: ".direnv.pre-move".to_owned(),
                        });
                    }
                    if !quarantine_entries.is_empty() {
                        let names = quarantine_entries
                            .iter()
                            .map(|entry| entry.original.clone())
                            .collect();
                        ops.push(PlannedOp {
                            id: format!("quarantine:{id}"),
                            depends_on: vec![move_op_id.clone()],
                            repo_id: Some(id.clone()),
                            kind: OpKind::QuarantineLocalState {
                                id: id.clone(),
                                checkout_path: dest.clone(),
                                entries: quarantine_entries,
                                has_envrc: checkout.has_envrc,
                            },
                            preconditions: vec![Condition::PathExists { path: dest.clone() }],
                            postconditions: vec![Condition::LocalStateQuarantined {
                                checkout: dest.clone(),
                                entries: names,
                            }],
                        });
                    }
                }

                // Leave temporary compatibility symlink at the old path (unless
                // this is a case-only rename where old and new collide on APFS).
                if !delta.case_only_rename {
                    ops.push(PlannedOp {
                        id: format!("compat-symlink:{id}"),
                        depends_on: vec![move_op_id.clone()],
                        repo_id: Some(id.clone()),
                        kind: OpKind::LeaveCompatSymlink {
                            id: id.clone(),
                            link_path: source.clone(),
                            target_path: dest.clone(),
                        },
                        preconditions: vec![Condition::PathExists { path: dest.clone() }],
                        postconditions: vec![Condition::SymlinkPointsTo {
                            link: source.clone(),
                            target: dest.clone(),
                        }],
                    });
                }

                if delta.needs_remote_update
                    && let Some(new_url) = delta.desired_clone_url.clone()
                {
                    ops.push(PlannedOp {
                        id: format!("set-origin:{id}"),
                        depends_on: vec![move_op_id.clone()],
                        repo_id: Some(id.clone()),
                        kind: OpKind::SetOriginUrl {
                            id: id.clone(),
                            checkout_path: dest.clone(),
                            old_url: delta.observed_origin_url.clone(),
                            new_url: new_url.clone(),
                        },
                        preconditions: vec![Condition::PathExists { path: dest.clone() }],
                        postconditions: vec![Condition::OriginUrlEquals {
                            checkout: dest.clone(),
                            url: new_url,
                        }],
                    });
                }

                ops.push(PlannedOp {
                    id: format!("trust:{id}"),
                    depends_on: vec![move_op_id.clone()],
                    repo_id: Some(id.clone()),
                    kind: OpKind::RegisterWorkspaceTrust {
                        id: id.clone(),
                        checkout_path: dest.clone(),
                        worktrees_path: dst_wt.clone(),
                    },
                    preconditions: vec![Condition::PathExists { path: dest.clone() }],
                    postconditions: vec![Condition::WorkspaceTrusted {
                        paths: vec![dest.clone(), dst_wt],
                    }],
                });

                if let Some(checkout) = obs {
                    final_checkout_info.push((Some(id), dest, Some(move_op_id), checkout));
                }
            }
            DeltaKind::RemoteDrift => {
                let (Some(id), Some(checkout_path), Some(new_url)) = (
                    delta.id.clone(),
                    delta.observed_path.clone(),
                    delta.desired_clone_url.clone(),
                ) else {
                    continue;
                };
                ops.push(PlannedOp {
                    id: format!("set-origin:{id}"),
                    depends_on: vec![],
                    repo_id: Some(id.clone()),
                    kind: OpKind::SetOriginUrl {
                        id,
                        checkout_path: checkout_path.clone(),
                        old_url: delta.observed_origin_url.clone(),
                        new_url: new_url.clone(),
                    },
                    preconditions: vec![Condition::PathExists {
                        path: checkout_path.clone(),
                    }],
                    postconditions: vec![Condition::OriginUrlEquals {
                        checkout: checkout_path,
                        url: new_url,
                    }],
                });
            }
            DeltaKind::ArchivedPresent => {
                let (Some(id), Some(checkout_path)) =
                    (delta.id.clone(), delta.observed_path.clone())
                else {
                    continue;
                };
                let obs = observed_by_path.get(checkout_path.as_path()).copied();
                let folder = checkout_path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| id.repo.clone());
                let (owner, repo_name) =
                    backup::name(delta.observed_origin_url.as_deref(), &folder);
                let backup_root = options
                    .backup_root
                    .clone()
                    .unwrap_or_else(|| PathBuf::from("~/backups/git-archive"));
                let backup_path = backup_root.join(owner).join(format!("{repo_name}.git"));
                let has_uncommitted = obs
                    .map(|c| c.dirty || c.untracked || c.stash_count > 0)
                    .unwrap_or(false);
                let remove_after_archive = options.confirm_retire && !has_uncommitted;

                let mut postconditions = vec![Condition::ArchivedInBackup {
                    checkout: checkout_path.clone(),
                    backup: backup_path.clone(),
                }];
                if remove_after_archive {
                    postconditions.push(Condition::PathAbsent {
                        path: checkout_path.clone(),
                    });
                }

                ops.push(PlannedOp {
                    id: format!("archive:{id}"),
                    depends_on: vec![],
                    repo_id: Some(id.clone()),
                    kind: OpKind::ArchiveCheckout {
                        id,
                        checkout_path: checkout_path.clone(),
                        backup_path,
                        remove_after_archive,
                    },
                    preconditions: vec![Condition::PathExists {
                        path: checkout_path,
                    }],
                    postconditions,
                });
            }
            DeltaKind::InSync | DeltaKind::Unmanaged => {
                if let Some(obs_path) = &delta.observed_path
                    && let Some(checkout) = observed_by_path.get(obs_path.as_path()).copied()
                {
                    final_checkout_info.push((delta.id.clone(), obs_path.clone(), None, checkout));
                }
            }
        }
    }

    // Plan cross-repo `core.hooksPath` rewrites whenever an absolute hooksPath
    // points inside a moved repository.
    if !moved_paths.is_empty() {
        for (repo_id, final_path, own_move_op, checkout) in final_checkout_info {
            let Some(hooks_path) = &checkout.core_hooks_path else {
                continue;
            };
            if !hooks_path.is_absolute() {
                continue;
            }
            for (old_root, (new_root, target_move_op)) in &moved_paths {
                if let Ok(rel) = hooks_path.strip_prefix(old_root) {
                    let new_hooks_path = if rel.as_os_str().is_empty() {
                        new_root.clone()
                    } else {
                        new_root.join(rel)
                    };
                    let mut deps = vec![target_move_op.clone()];
                    if let Some(own) = &own_move_op
                        && own != target_move_op
                    {
                        deps.push(own.clone());
                    }
                    let label = repo_id
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| final_path.display().to_string());
                    ops.push(PlannedOp {
                        id: format!("rewrite-hooks:{label}"),
                        depends_on: deps,
                        repo_id: repo_id.clone(),
                        kind: OpKind::RewriteHooksPath {
                            id: repo_id,
                            checkout_path: final_path.clone(),
                            old_path: hooks_path.clone(),
                            new_path: new_hooks_path.clone(),
                        },
                        preconditions: vec![Condition::PathExists {
                            path: final_path.clone(),
                        }],
                        postconditions: vec![Condition::HooksPathEquals {
                            checkout: final_path,
                            path: new_hooks_path,
                        }],
                    });
                    break;
                }
            }
        }
    }

    // Optional atomic `~/code` symlink swap runs after all checkout moves/clones.
    if let (Some(link_path), Some(target_path)) = (&options.code_symlink, &options.code_target) {
        let deps: Vec<OpId> = ops
            .iter()
            .filter(|op| matches!(op.kind, OpKind::Clone { .. } | OpKind::MoveCheckout { .. }))
            .map(|op| op.id.clone())
            .collect();
        ops.push(PlannedOp {
            id: "swap-code-symlink".to_owned(),
            depends_on: deps,
            repo_id: None,
            kind: OpKind::SwapCodeSymlink {
                link_path: link_path.clone(),
                target_path: target_path.clone(),
            },
            preconditions: vec![
                Condition::PathExists {
                    path: target_path.clone(),
                },
                Condition::CodeDirSafeToSwap {
                    path: link_path.clone(),
                },
            ],
            postconditions: vec![Condition::SymlinkPointsTo {
                link: link_path.clone(),
                target: target_path.clone(),
            }],
        });
    }

    CheckoutPlan {
        operations: topo_sort(ops),
        skipped_conflicts: diff.conflicts.len(),
    }
}

/// Deterministic topological sort (Kahn's algorithm) preserving insertion order
/// among ready nodes.
fn topo_sort(ops: Vec<PlannedOp>) -> Vec<PlannedOp> {
    let index_by_id: BTreeMap<String, usize> = ops
        .iter()
        .enumerate()
        .map(|(idx, op)| (op.id.clone(), idx))
        .collect();
    let mut in_degree = vec![0usize; ops.len()];
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); ops.len()];

    for (idx, op) in ops.iter().enumerate() {
        let unique_deps: BTreeSet<&str> = op.depends_on.iter().map(String::as_str).collect();
        for dep in unique_deps {
            if let Some(&dep_idx) = index_by_id.get(dep) {
                in_degree[idx] += 1;
                dependents[dep_idx].push(idx);
            }
        }
    }

    let mut queue: VecDeque<usize> = in_degree
        .iter()
        .enumerate()
        .filter_map(|(idx, &deg)| (deg == 0).then_some(idx))
        .collect();
    let mut order = Vec::with_capacity(ops.len());
    let mut visited = vec![false; ops.len()];

    while let Some(idx) = queue.pop_front() {
        visited[idx] = true;
        order.push(idx);
        for &next in &dependents[idx] {
            in_degree[next] = in_degree[next].saturating_sub(1);
            if in_degree[next] == 0 {
                queue.push_back(next);
            }
        }
    }

    // Append any remaining nodes defensively if a cycle were ever constructed.
    for (idx, done) in visited.iter().enumerate() {
        if !done {
            order.push(idx);
        }
    }

    let mut slots: Vec<Option<PlannedOp>> = ops.into_iter().map(Some).collect();
    order
        .into_iter()
        .filter_map(|idx| slots[idx].take())
        .collect()
}
