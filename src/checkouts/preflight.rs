//! Preflight validator for planned checkout mutations.
//!
//! Verifies source existence, destination absence (with case-only APFS rename
//! allowance), absence of move chains/cycles or collisions, same-filesystem
//! moves, absence of active git locks, views symlink safety before swap (never
//! clobbering any ancestor of managed roots or planned destinations), and
//! zero-data-loss retirement invariants.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::diff::is_case_only_difference;
use super::observe::{ObservedCheckouts, detect_active_locks};
use super::plan::{CheckoutPlan, OpId, OpKind};
use crate::system::{Failure, FileKind, System, is_inside};

/// Category of preflight failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PreflightIssueKind {
    MissingSource,
    DestinationExists,
    DestinationCollision,
    MoveChainOrCycle,
    CrossFilesystemMove,
    ActiveGitLocks,
    UnsafeCodeDir,
    UnsafeRetireDirtyCheckout,
}

/// One preflight check failure that blocks applying a plan.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightIssue {
    pub op_id: OpId,
    pub kind: PreflightIssueKind,
    pub path: PathBuf,
    pub detail: String,
}

/// Result of running preflight validation over a [`CheckoutPlan`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreflightReport {
    pub ok: bool,
    pub issues: Vec<PreflightIssue>,
}

/// Pure graph check for move chains, cycles, and destination collisions.
pub fn check_move_graph(plan: &CheckoutPlan) -> Vec<PreflightIssue> {
    let mut issues = Vec::new();
    let mut sources: BTreeSet<PathBuf> = BTreeSet::new();
    let mut destinations: BTreeMap<PathBuf, OpId> = BTreeMap::new();
    let mut moves: Vec<(&OpId, &Path, &Path)> = Vec::new();

    for op in &plan.operations {
        match &op.kind {
            OpKind::MoveCheckout {
                source,
                destination,
                ..
            }
            | OpKind::MoveWorktrees {
                source,
                destination,
                ..
            } => {
                sources.insert(source.clone());
                if let Some(prev_op) = destinations.insert(destination.clone(), op.id.clone()) {
                    issues.push(PreflightIssue {
                        op_id: op.id.clone(),
                        kind: PreflightIssueKind::DestinationCollision,
                        path: destination.clone(),
                        detail: format!(
                            "destination {} is targeted by both {prev_op} and {}",
                            destination.display(),
                            op.id
                        ),
                    });
                }
                moves.push((&op.id, source.as_path(), destination.as_path()));
            }
            _ => {}
        }
    }

    for (op_id, source, destination) in moves {
        if sources.contains(destination) && !is_case_only_difference(source, destination) {
            issues.push(PreflightIssue {
                op_id: op_id.clone(),
                kind: PreflightIssueKind::MoveChainOrCycle,
                path: destination.to_path_buf(),
                detail: format!(
                    "move {} -> {} forms a chain or cycle with another planned move",
                    source.display(),
                    destination.display()
                ),
            });
        }
    }

    issues
}

/// Runs full preflight validation against the live system state.
pub fn validate_plan(
    system: &impl System,
    plan: &CheckoutPlan,
    observed: &ObservedCheckouts,
) -> Result<PreflightReport, Failure> {
    let mut issues = check_move_graph(plan);
    let observed_by_path: BTreeMap<&Path, _> = observed
        .checkouts
        .iter()
        .map(|checkout| (checkout.path.as_path(), checkout))
        .collect();

    for op in &plan.operations {
        match &op.kind {
            OpKind::MoveCheckout {
                source,
                destination,
                case_only_temp,
                ..
            } => {
                validate_move(
                    system,
                    &op.id,
                    source,
                    destination,
                    case_only_temp.as_deref(),
                    &mut issues,
                )?;
                // Check active git locks freshly on disk as well as in observed facts.
                let git_dir = observed_by_path
                    .get(source.as_path())
                    .map(|c| c.git_dir.clone())
                    .unwrap_or_else(|| source.join(".git"));
                let mut locks = detect_active_locks(system, &git_dir)?;
                if let Some(obs) = observed_by_path.get(source.as_path()) {
                    for lock in &obs.active_locks {
                        if !locks.contains(lock) {
                            locks.push(lock.clone());
                        }
                    }
                }
                if !locks.is_empty() {
                    locks.sort();
                    issues.push(PreflightIssue {
                        op_id: op.id.clone(),
                        kind: PreflightIssueKind::ActiveGitLocks,
                        path: source.clone(),
                        detail: format!(
                            "active git lock(s) in {}: {}",
                            source.display(),
                            locks.join(", ")
                        ),
                    });
                }
            }
            OpKind::MoveWorktrees {
                source,
                destination,
                case_only_temp,
                ..
            } => {
                validate_move(
                    system,
                    &op.id,
                    source,
                    destination,
                    case_only_temp.as_deref(),
                    &mut issues,
                )?;
            }
            OpKind::SwapCodeSymlink { link_path, .. } => {
                if let Some(protected) =
                    protected_path_under_code_link(system, link_path, plan, observed)
                {
                    issues.push(PreflightIssue {
                        op_id: op.id.clone(),
                        kind: PreflightIssueKind::UnsafeCodeDir,
                        path: protected.clone(),
                        detail: format!(
                            "{} contains or equals managed root {}; pass a dedicated views symlink path to --code-symlink",
                            link_path.display(),
                            protected.display(),
                        ),
                    });
                } else if let Some(unsafe_entry) = find_unsafe_code_entry(system, link_path)? {
                    issues.push(PreflightIssue {
                        op_id: op.id.clone(),
                        kind: PreflightIssueKind::UnsafeCodeDir,
                        path: unsafe_entry.clone(),
                        detail: format!(
                            "{} contains non-symlink entry {}; refusing to swap {}",
                            link_path.display(),
                            unsafe_entry.display(),
                            link_path.display()
                        ),
                    });
                }
            }
            OpKind::ArchiveCheckout {
                checkout_path,
                remove_after_archive,
                ..
            } => {
                if *remove_after_archive
                    && let Some(obs) = observed_by_path.get(checkout_path.as_path())
                    && (obs.dirty || obs.untracked || obs.stash_count > 0)
                {
                    issues.push(PreflightIssue {
                        op_id: op.id.clone(),
                        kind: PreflightIssueKind::UnsafeRetireDirtyCheckout,
                        path: checkout_path.clone(),
                        detail: format!(
                            "refusing to remove {} with uncommitted changes, untracked files, or stashes",
                            checkout_path.display()
                        ),
                    });
                }
            }
            _ => {}
        }
    }

    Ok(PreflightReport {
        ok: issues.is_empty(),
        issues,
    })
}

fn validate_move(
    system: &impl System,
    op_id: &str,
    source: &Path,
    destination: &Path,
    case_only_temp: Option<&Path>,
    issues: &mut Vec<PreflightIssue>,
) -> Result<(), Failure> {
    let src_meta = system.metadata(source)?;
    if src_meta.is_none() {
        issues.push(PreflightIssue {
            op_id: op_id.to_owned(),
            kind: PreflightIssueKind::MissingSource,
            path: source.to_path_buf(),
            detail: format!("source {} does not exist", source.display()),
        });
        return Ok(());
    }

    let dst_meta = system.metadata(destination)?;
    if dst_meta.is_some() {
        let same_case_only = case_only_temp.is_some()
            && is_case_only_difference(source, destination)
            && system.file_id(source)? == system.file_id(destination)?;
        if !same_case_only {
            issues.push(PreflightIssue {
                op_id: op_id.to_owned(),
                kind: PreflightIssueKind::DestinationExists,
                path: destination.to_path_buf(),
                detail: format!("destination {} already exists", destination.display()),
            });
        }
    }

    if let Some(temp) = case_only_temp
        && system.metadata(temp)?.is_some()
    {
        issues.push(PreflightIssue {
            op_id: op_id.to_owned(),
            kind: PreflightIssueKind::DestinationExists,
            path: temp.to_path_buf(),
            detail: format!("temporary rename path {} already exists", temp.display()),
        });
    }

    if let (Ok(src_vol), Some(dst_vol)) = (
        system.volume(source),
        existing_ancestor_volume(system, destination),
    ) && src_vol != dst_vol
    {
        issues.push(PreflightIssue {
            op_id: op_id.to_owned(),
            kind: PreflightIssueKind::CrossFilesystemMove,
            path: destination.to_path_buf(),
            detail: format!(
                "source {} (volume {src_vol}) and destination {} (volume {dst_vol}) are on different filesystems",
                source.display(),
                destination.display()
            ),
        });
    }

    Ok(())
}

fn existing_ancestor_volume(system: &impl System, path: &Path) -> Option<u64> {
    let mut current = path.parent();
    while let Some(candidate) = current {
        if let Ok(vol) = system.volume(candidate) {
            return Some(vol);
        }
        current = candidate.parent();
    }
    None
}

/// Checks whether `link_path` would clobber `canonical_root`,
/// `workspaces_root`, or any planned checkout/worktree destination (for example
/// when `link_path` is an ancestor directory holding managed roots).
fn protected_path_under_code_link(
    system: &impl System,
    link_path: &Path,
    plan: &CheckoutPlan,
    observed: &ObservedCheckouts,
) -> Option<PathBuf> {
    let resolved_link = system
        .real_path(link_path)
        .unwrap_or_else(|_| link_path.to_path_buf());
    let mut protected: Vec<&Path> = vec![observed.canonical_root.as_path()];
    if let Some(ws_root) = observed.workspaces_root.as_deref() {
        protected.push(ws_root);
    }
    for op in &plan.operations {
        match &op.kind {
            OpKind::Clone { destination, .. }
            | OpKind::MoveCheckout { destination, .. }
            | OpKind::MoveWorktrees { destination, .. } => {
                protected.push(destination.as_path());
            }
            _ => {}
        }
    }
    for candidate in protected {
        if is_inside(candidate, link_path) {
            return Some(candidate.to_path_buf());
        }
        let resolved_candidate = system
            .real_path(candidate)
            .unwrap_or_else(|_| candidate.to_path_buf());
        if is_inside(&resolved_candidate, &resolved_link) {
            return Some(candidate.to_path_buf());
        }
    }
    None
}

/// Checks whether `path` is safe to swap with a symlink:
/// - Missing or already a symlink: safe (`Ok(None)`).
/// - Regular file or other: unsafe (`Ok(Some(path))`).
/// - Directory: safe only if every descendant is a symlink, directory, or `.DS_Store`.
pub fn find_unsafe_code_entry(
    system: &impl System,
    path: &Path,
) -> Result<Option<PathBuf>, Failure> {
    let Some(meta) = system.metadata(path)? else {
        return Ok(None);
    };
    match meta.kind {
        FileKind::Symlink => Ok(None),
        FileKind::Dir => walk_code_dir_safety(system, path),
        _ => Ok(Some(path.to_path_buf())),
    }
}

fn walk_code_dir_safety(system: &impl System, dir: &Path) -> Result<Option<PathBuf>, Failure> {
    for name in system.list_dir(dir)? {
        let name_str = name.to_string_lossy();
        let child = dir.join(&name);
        let Some(meta) = system.metadata(&child)? else {
            continue;
        };
        match meta.kind {
            FileKind::Symlink => {}
            FileKind::Dir => {
                if let Some(bad) = walk_code_dir_safety(system, &child)? {
                    return Ok(Some(bad));
                }
            }
            FileKind::File if name_str == ".DS_Store" => {}
            _ => return Ok(Some(child)),
        }
    }
    Ok(None)
}
