//! Idempotent checkout plan executor with postcondition checks and
//! zero-data-loss invariants.

use std::collections::BTreeSet;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::observe::ObservedCheckouts;
use super::plan::{CheckoutPlan, OpId, OpKind};
use super::preflight::{PreflightReport, validate_plan};
use super::trust::{ReadOnlyTrustFs, SystemTrustFs, TrustAdapterResult, TrustRegistry};
use crate::archive;
use crate::backup;
use crate::model::Oid;
use crate::system::{Failure, FileKind, System, args as git_args};

/// Execution outcome for one planned operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OpOutcome {
    Planned,
    Applied,
    AlreadySatisfied,
    Failed,
}

/// Execution result of one operation in [`ApplyReport`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OpResult {
    pub op_id: OpId,
    pub kind: OpKind,
    pub outcome: OpOutcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub trust_results: Vec<TrustAdapterResult>,
}

/// Complete report from running [`apply_plan`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApplyReport {
    pub dry_run: bool,
    pub preflight: PreflightReport,
    pub results: Vec<OpResult>,
}

impl ApplyReport {
    pub fn succeeded(&self) -> bool {
        self.preflight.ok
            && !self
                .results
                .iter()
                .any(|result| result.outcome == OpOutcome::Failed)
    }
}

/// Applies `plan` idempotently in topological dependency order.
///
/// Runs preflight validation first. Under `dry_run`, mutates nothing and marks
/// every operation as [`OpOutcome::Planned`]. Otherwise, checks each
/// operation's postcondition before executing and skips operations already
/// satisfied.
pub fn apply_plan(
    system: &mut impl System,
    plan: &CheckoutPlan,
    observed: &ObservedCheckouts,
    trust_registry: &TrustRegistry,
    dry_run: bool,
) -> Result<ApplyReport, Failure> {
    let preflight = validate_plan(system, plan, observed)?;

    if dry_run {
        let results = plan
            .operations
            .iter()
            .map(|op| OpResult {
                op_id: op.id.clone(),
                kind: op.kind.clone(),
                outcome: OpOutcome::Planned,
                detail: None,
                trust_results: vec![],
            })
            .collect();
        return Ok(ApplyReport {
            dry_run: true,
            preflight,
            results,
        });
    }

    if !preflight.ok {
        return Ok(ApplyReport {
            dry_run: false,
            preflight,
            results: vec![],
        });
    }

    let mut failed_ops: BTreeSet<OpId> = BTreeSet::new();
    let mut results = Vec::with_capacity(plan.operations.len());

    for op in &plan.operations {
        if let Some(failed_dep) = op
            .depends_on
            .iter()
            .find(|dep| failed_ops.contains(dep.as_str()))
        {
            failed_ops.insert(op.id.clone());
            results.push(OpResult {
                op_id: op.id.clone(),
                kind: op.kind.clone(),
                outcome: OpOutcome::Failed,
                detail: Some(format!("skipped because dependency {failed_dep} failed")),
                trust_results: vec![],
            });
            continue;
        }

        if is_op_satisfied(system, &op.kind, trust_registry)? {
            results.push(OpResult {
                op_id: op.id.clone(),
                kind: op.kind.clone(),
                outcome: OpOutcome::AlreadySatisfied,
                detail: None,
                trust_results: vec![],
            });
            continue;
        }

        match execute_op(system, &op.kind, trust_registry) {
            Ok(trust_results) => {
                if is_op_satisfied(system, &op.kind, trust_registry)? {
                    results.push(OpResult {
                        op_id: op.id.clone(),
                        kind: op.kind.clone(),
                        outcome: OpOutcome::Applied,
                        detail: None,
                        trust_results,
                    });
                } else {
                    failed_ops.insert(op.id.clone());
                    results.push(OpResult {
                        op_id: op.id.clone(),
                        kind: op.kind.clone(),
                        outcome: OpOutcome::Failed,
                        detail: Some("postcondition check failed after execution".to_owned()),
                        trust_results,
                    });
                }
            }
            Err(failure) => {
                failed_ops.insert(op.id.clone());
                results.push(OpResult {
                    op_id: op.id.clone(),
                    kind: op.kind.clone(),
                    outcome: OpOutcome::Failed,
                    detail: Some(failure.detail),
                    trust_results: vec![],
                });
            }
        }
    }

    Ok(ApplyReport {
        dry_run: false,
        preflight,
        results,
    })
}

/// Checks whether `kind`'s postcondition is already satisfied on disk.
fn is_op_satisfied(
    system: &impl System,
    kind: &OpKind,
    trust_registry: &TrustRegistry,
) -> Result<bool, Failure> {
    match kind {
        OpKind::Clone { destination, .. } => {
            Ok(system.metadata(&destination.join(".git"))?.is_some())
        }
        OpKind::MoveCheckout {
            source,
            destination,
            case_only_temp,
            ..
        } => {
            if case_only_temp.is_some() {
                // On case-insensitive filesystems, check exact directory entry name.
                Ok(has_exact_dir_entry(system, destination)?)
            } else {
                let dst_exists = system.metadata(&destination.join(".git"))?.is_some();
                let src_is_dir = matches!(
                    system.metadata(source)?,
                    Some(meta) if meta.kind == FileKind::Dir
                );
                Ok(dst_exists && !src_is_dir)
            }
        }
        OpKind::MoveWorktrees {
            source,
            destination,
            case_only_temp,
            ..
        } => {
            if case_only_temp.is_some() {
                Ok(has_exact_dir_entry(system, destination)?)
            } else {
                let dst_exists = system.metadata(destination)?.is_some();
                let src_exists = system.metadata(source)?.is_some();
                Ok(dst_exists && !src_exists)
            }
        }
        OpKind::QuarantineLocalState {
            checkout_path,
            entries,
            ..
        } => {
            for entry in entries {
                if system
                    .metadata(&checkout_path.join(&entry.original))?
                    .is_some()
                {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        OpKind::RewriteHooksPath {
            checkout_path,
            new_path,
            ..
        } => {
            let done = system.git(
                checkout_path,
                &git_args(["config", "--local", "--get", "core.hooksPath"]),
            )?;
            Ok(done.success()
                && Path::new(String::from_utf8_lossy(&done.stdout).trim()) == new_path.as_path())
        }
        OpKind::RepairWorktrees {
            checkout_path,
            worktree_paths,
            ..
        } => {
            // Postcondition: every linked worktree's `.git` file points into
            // `checkout_path/.git/worktrees/...`.
            let expected_prefix = system
                .real_path(&checkout_path.join(".git").join("worktrees"))
                .unwrap_or_else(|_| checkout_path.join(".git").join("worktrees"));
            for wt in worktree_paths {
                let Some(bytes) = system.read_file(&wt.join(".git"))? else {
                    return Ok(false);
                };
                let text = String::from_utf8_lossy(&bytes);
                let Some(gitdir) = text.trim().strip_prefix("gitdir:") else {
                    return Ok(false);
                };
                let gitdir_path = PathBuf::from(gitdir.trim());
                let gitdir_abs = if gitdir_path.is_absolute() {
                    gitdir_path
                } else {
                    wt.join(gitdir_path)
                };
                let resolved = system.real_path(&gitdir_abs).unwrap_or(gitdir_abs);
                if !resolved.starts_with(&expected_prefix) {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        OpKind::LeaveCompatSymlink {
            link_path,
            target_path,
            ..
        }
        | OpKind::SwapCodeSymlink {
            link_path,
            target_path,
        } => Ok(system.read_link(link_path)?.as_deref() == Some(target_path.as_path())),
        OpKind::SetOriginUrl {
            checkout_path,
            new_url,
            ..
        } => {
            let done = system.git(
                checkout_path,
                &git_args(["config", "--local", "--get", "remote.origin.url"]),
            )?;
            Ok(done.success() && String::from_utf8_lossy(&done.stdout).trim() == new_url)
        }
        OpKind::RegisterWorkspaceTrust {
            checkout_path,
            worktrees_path,
            workspace_paths,
            ..
        } => {
            let paths = trust_target_paths(checkout_path, worktrees_path, workspace_paths);
            let fs = ReadOnlyTrustFs::new(system);
            trust_registry.all_installed_trusted(&fs, &paths)
        }
        OpKind::ArchiveCheckout {
            checkout_path,
            backup_path,
            remove_after_archive,
            ..
        } => {
            if *remove_after_archive {
                Ok(system.metadata(checkout_path)?.is_none()
                    && system.metadata(backup_path)?.is_some())
            } else {
                // Verify backup exists and holds all current local branch tips.
                if system.metadata(backup_path)?.is_none() {
                    return Ok(false);
                }
                let branches = list_local_branches(system, checkout_path)?;
                if branches.is_empty() {
                    return Ok(true);
                }
                let tips: BTreeSet<Oid> = branches.iter().map(|(_, oid)| *oid).collect();
                let backup_facts = backup::read(system, backup_path, &tips)?;
                let archived_tips: BTreeSet<Oid> = backup_facts
                    .archives
                    .iter()
                    .filter(|a| a.compared == Some(true))
                    .map(|a| a.oid)
                    .collect();
                Ok(tips.is_subset(&archived_tips))
            }
        }
    }
}

fn has_exact_dir_entry(system: &impl System, path: &Path) -> Result<bool, Failure> {
    let Some(parent) = path.parent() else {
        return Ok(system.metadata(path)?.is_some());
    };
    let Some(name) = path.file_name() else {
        return Ok(false);
    };
    if system.metadata(parent)?.is_none() {
        return Ok(false);
    }
    Ok(system.list_dir(parent)?.iter().any(|entry| entry == name))
}

fn execute_op(
    system: &mut impl System,
    kind: &OpKind,
    trust_registry: &TrustRegistry,
) -> Result<Vec<TrustAdapterResult>, Failure> {
    match kind {
        OpKind::Clone {
            clone_url,
            destination,
            default_branch,
            ..
        } => {
            if let Some(parent) = destination.parent() {
                system.create_dir(parent)?;
            }
            let work_dir = destination
                .parent()
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            let done = system.git_act(
                &work_dir,
                &git_args([
                    "clone".as_ref(),
                    "--branch".as_ref(),
                    OsStr::new(default_branch),
                    OsStr::new(clone_url),
                    destination.as_os_str(),
                ]),
            )?;
            if !done.success() {
                // Retry without `--branch` in case the remote has an unborn or different HEAD.
                let fallback = system.git_act(
                    &work_dir,
                    &git_args([
                        "clone".as_ref(),
                        OsStr::new(clone_url),
                        destination.as_os_str(),
                    ]),
                )?;
                if !fallback.success() {
                    return Err(Failure::step_failed(format!(
                        "git clone {clone_url} failed: {}",
                        fallback.stderr.trim()
                    )));
                }
            }
            Ok(vec![])
        }
        OpKind::MoveCheckout {
            source,
            destination,
            case_only_temp,
            ..
        }
        | OpKind::MoveWorktrees {
            source,
            destination,
            case_only_temp,
            ..
        } => {
            if let Some(parent) = destination.parent() {
                system.create_dir(parent)?;
            }
            if let Some(temp) = case_only_temp {
                system.rename(source, temp)?;
                system.rename(temp, destination)?;
            } else {
                system.rename(source, destination)?;
            }
            Ok(vec![])
        }
        OpKind::QuarantineLocalState {
            checkout_path,
            entries,
            has_envrc,
            ..
        } => {
            for entry in entries {
                let from = checkout_path.join(&entry.original);
                if system.metadata(&from)?.is_none() {
                    continue;
                }
                let to = free_quarantine_path(system, checkout_path, &entry.quarantine)?;
                system.rename(&from, &to)?;
            }
            if *has_envrc {
                // Best-effort `direnv allow`; ignore if `direnv` is not installed.
                let _ = system.run(checkout_path, OsStr::new("direnv"), &git_args(["allow"]));
            }
            Ok(vec![])
        }
        OpKind::RewriteHooksPath {
            checkout_path,
            new_path,
            ..
        } => {
            let done = system.git_act(
                checkout_path,
                &git_args([
                    "config".as_ref(),
                    "--local".as_ref(),
                    "core.hooksPath".as_ref(),
                    new_path.as_os_str(),
                ]),
            )?;
            if !done.success() {
                return Err(Failure::step_failed(format!(
                    "git config core.hooksPath failed: {}",
                    done.stderr.trim()
                )));
            }
            Ok(vec![])
        }
        OpKind::RepairWorktrees {
            checkout_path,
            worktree_paths,
            ..
        } => {
            let mut argv: Vec<OsString> = git_args([
                "-c",
                "gc.auto=0",
                "-c",
                "maintenance.auto=false",
                "worktree",
                "repair",
            ]);
            for wt in worktree_paths {
                argv.push(wt.as_os_str().to_owned());
            }
            let done = system.git_act(checkout_path, &argv)?;
            if !done.success() {
                return Err(Failure::step_failed(format!(
                    "git worktree repair failed: {}",
                    done.stderr.trim()
                )));
            }
            Ok(vec![])
        }
        OpKind::LeaveCompatSymlink {
            link_path,
            target_path,
            ..
        } => {
            system.symlink(target_path, link_path)?;
            Ok(vec![])
        }
        OpKind::SetOriginUrl {
            checkout_path,
            old_url,
            new_url,
            ..
        } => {
            let argv = if old_url.is_some() {
                git_args(["remote", "set-url", "origin", new_url])
            } else {
                git_args(["remote", "add", "origin", new_url])
            };
            let done = system.git_act(checkout_path, &argv)?;
            if !done.success() {
                return Err(Failure::step_failed(format!(
                    "git remote update failed: {}",
                    done.stderr.trim()
                )));
            }
            Ok(vec![])
        }
        OpKind::RegisterWorkspaceTrust {
            checkout_path,
            worktrees_path,
            workspace_paths,
            ..
        } => {
            let paths = trust_target_paths(checkout_path, worktrees_path, workspace_paths);
            let mut fs = SystemTrustFs::new(system);
            trust_registry.reconcile(&mut fs, &paths)
        }
        OpKind::ArchiveCheckout {
            checkout_path,
            backup_path,
            remove_after_archive,
            ..
        } => {
            let branches = list_local_branches(system, checkout_path)?;
            let now = system.now();
            let tips: BTreeSet<Oid> = branches.iter().map(|(_, oid)| *oid).collect();
            let existing = backup::read(system, backup_path, &tips)?.archives;
            let refs = archive::references(&branches, &existing, now);
            let git_dir = checkout_path.join(".git");
            let report = archive::write_and_compare(system, &git_dir, backup_path, &refs);
            if report.failed > 0 {
                return Err(Failure::step_failed(format!(
                    "archive verification failed for {} ({} failed)",
                    checkout_path.display(),
                    report.failed
                )));
            }
            if *remove_after_archive {
                let parent = checkout_path
                    .parent()
                    .ok_or_else(|| {
                        Failure::step_failed(format!(
                            "cannot remove {}: no parent directory",
                            checkout_path.display()
                        ))
                    })?
                    .to_path_buf();
                system.remove(checkout_path, &parent)?;
            }
            Ok(vec![])
        }
        OpKind::SwapCodeSymlink {
            link_path,
            target_path,
        } => {
            let parent = link_path
                .parent()
                .ok_or_else(|| {
                    Failure::step_failed(format!("{}: no parent directory", link_path.display()))
                })?
                .to_path_buf();
            match system.metadata(link_path)? {
                Some(meta) if meta.kind == FileKind::Symlink => {
                    // Atomic symlink swap via sibling temporary symlink + rename.
                    let name = link_path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "views".to_owned());
                    let tmp_link = parent.join(format!(".{name}.swap-tmp.{}", system.pid()));
                    if system.metadata(&tmp_link)?.is_some() {
                        system.remove(&tmp_link, &parent)?;
                    }
                    system.symlink(target_path, &tmp_link)?;
                    system.rename(&tmp_link, link_path)?;
                }
                Some(meta) if meta.kind == FileKind::Dir => {
                    system.remove(link_path, &parent)?;
                    system.symlink(target_path, link_path)?;
                }
                None => {
                    system.create_dir(&parent)?;
                    system.symlink(target_path, link_path)?;
                }
                Some(_) => {
                    return Err(Failure::step_failed(format!(
                        "refusing to swap non-directory {}",
                        link_path.display()
                    )));
                }
            }
            Ok(vec![])
        }
    }
}

fn trust_target_paths(
    checkout_path: &Path,
    worktrees_path: &Path,
    workspace_paths: &[PathBuf],
) -> Vec<PathBuf> {
    let mut paths = vec![checkout_path.to_path_buf(), worktrees_path.to_path_buf()];
    for ws in workspace_paths {
        if !paths.contains(ws) {
            paths.push(ws.clone());
        }
    }
    paths
}

fn free_quarantine_path(
    system: &impl System,
    checkout_path: &Path,
    base_name: &str,
) -> Result<PathBuf, Failure> {
    let first = checkout_path.join(base_name);
    if system.metadata(&first)?.is_none() {
        return Ok(first);
    }
    for n in 2..=1000 {
        let candidate = checkout_path.join(format!("{base_name}-{n}"));
        if system.metadata(&candidate)?.is_none() {
            return Ok(candidate);
        }
    }
    Err(Failure::step_failed(format!(
        "could not find free quarantine name for {base_name} in {}",
        checkout_path.display()
    )))
}

fn list_local_branches(
    system: &impl System,
    checkout_path: &Path,
) -> Result<Vec<(String, Oid)>, Failure> {
    let done = system.git(
        checkout_path,
        &git_args([
            "for-each-ref",
            "--format=%(refname:short) %(objectname)",
            "refs/heads/",
        ]),
    )?;
    if !done.success() {
        return Ok(Vec::new());
    }
    let text = String::from_utf8_lossy(&done.stdout);
    let mut branches = Vec::new();
    for line in text.lines() {
        if let Some((name, hex)) = line.trim().split_once(' ')
            && let Some(oid) = Oid::from_hex(hex)
        {
            branches.push((name.to_owned(), oid));
        }
    }
    Ok(branches)
}
