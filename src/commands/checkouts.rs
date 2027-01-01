//! `checkouts`: observe, diff, plan, apply, and verify canonical local
//! checkouts against a multi-forge catalog.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use clap::Subcommand;
use serde::Serialize;

use crate::checkouts::apply::{ApplyReport, OpOutcome, apply_plan};
use crate::checkouts::catalog::Catalog;
use crate::checkouts::diff::{Conflict, DeltaKind, DiffResult, diff};
use crate::checkouts::observe::{ObservedCheckouts, observe_checkouts_with_aliases};
use crate::checkouts::plan::{CheckoutPlan, PlanOptions, plan};
use crate::checkouts::preflight::{PreflightReport, validate_plan};
use crate::checkouts::script::emit_script;
use crate::checkouts::trust::TrustRegistry;
use crate::cli::{DryRunArg, Format, FormatArg};
use crate::commands::{Status, print_json};
use crate::config::{LayoutConfig, LayoutOverrides};
use crate::model::ids::CommandName;
use crate::model::report::SCHEMA;
use crate::names;
use crate::system::{Failure, System};

#[derive(Subcommand, Clone, Debug, PartialEq, Eq)]
pub enum Command {
    /// Observe checkouts fresh and classify each against the catalog
    Status(StatusArgs),
    /// Build a safe dependency-ordered reconciliation plan (and optionally emit a script)
    Plan(PlanArgs),
    /// Apply the reconciliation plan idempotently with preflight and postcondition checks
    Apply(ApplyArgs),
    /// Re-observe checkouts and exit non-zero if any drift or conflicts remain
    Verify(StatusArgs),
}

/// Shared catalog and root arguments for every `checkouts` subcommand.
#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct CatalogArgs {
    /// Path to the canonical multi-forge catalog JSON (supports process substitution)
    #[arg(long, value_name = "file")]
    pub catalog: PathBuf,
    /// Canonical checkout root (overrides GIT_WORKTREE_MANAGER__REPOS_ROOT / config.yaml)
    #[arg(long = "repos-root", alias = "root", value_name = "dir")]
    pub root: Option<PathBuf>,
    /// Optional external linked workspaces root (overrides GIT_WORKTREE_MANAGER__WORKSPACES_ROOT / config.yaml; falls back to sibling <repo>.worktrees/)
    #[arg(long = "workspaces-root", value_name = "dir")]
    pub workspaces_root: Option<PathBuf>,
    /// Legacy checkout roots to scan during migration (repeatable)
    #[arg(long = "legacy-root", value_name = "dir")]
    pub legacy_roots: Vec<PathBuf>,
    /// Extra SSH host alias to canonical FQDN forge mapping `alias=fqdn` (repeatable)
    #[arg(long = "ssh-alias", value_name = "alias=fqdn")]
    pub ssh_aliases: Vec<String>,
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct StatusArgs {
    #[command(flatten)]
    pub catalog: CatalogArgs,
    #[command(flatten)]
    pub format: FormatArg,
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct PlanArgs {
    #[command(flatten)]
    pub catalog: CatalogArgs,
    /// Write one auditable bash migration script supporting --dry-run to this path
    #[arg(long, value_name = "file")]
    pub emit_script: Option<PathBuf>,
    /// Confirm removal of clean archived/absent checkouts after bare-repo archiving
    #[arg(long)]
    pub confirm_retire: bool,
    /// Only plan missing checkouts (clone and trust newly provisioned repos)
    #[arg(long)]
    pub only_missing: bool,
    /// Path to the views symlink to swap atomically after moves (overrides GIT_WORKTREE_MANAGER__VIEWS_SYMLINK / config.yaml)
    #[arg(
        long,
        alias = "views-symlink",
        value_name = "path",
        requires = "code_target"
    )]
    pub code_symlink: Option<PathBuf>,
    /// Target directory/derivation for the views symlink swap
    #[arg(long, value_name = "path")]
    pub code_target: Option<PathBuf>,
    #[command(flatten)]
    pub format: FormatArg,
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct ApplyArgs {
    #[command(flatten)]
    pub catalog: CatalogArgs,
    #[command(flatten)]
    pub dry_run: DryRunArg,
    /// Confirm removal of clean archived/absent checkouts after bare-repo archiving
    #[arg(long)]
    pub confirm_retire: bool,
    /// Only apply missing checkouts (clone and trust newly provisioned repos)
    #[arg(long)]
    pub only_missing: bool,
    /// Path to the views symlink to swap atomically after moves (overrides GIT_WORKTREE_MANAGER__VIEWS_SYMLINK / config.yaml)
    #[arg(
        long,
        alias = "views-symlink",
        value_name = "path",
        requires = "code_target"
    )]
    pub code_symlink: Option<PathBuf>,
    /// Target directory/derivation for the views symlink swap
    #[arg(long, value_name = "path")]
    pub code_target: Option<PathBuf>,
    #[command(flatten)]
    pub format: FormatArg,
}

#[derive(Serialize)]
struct StatusReport {
    schema: u32,
    command: CommandName,
    canonical_root: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspaces_root: Option<PathBuf>,
    observed: ObservedCheckouts,
    diff: DiffResult,
}

#[derive(Serialize)]
struct PlanReport {
    schema: u32,
    command: CommandName,
    canonical_root: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspaces_root: Option<PathBuf>,
    diff: DiffResult,
    plan: CheckoutPlan,
    preflight: PreflightReport,
    #[serde(skip_serializing_if = "Option::is_none")]
    emitted_script: Option<PathBuf>,
}

#[derive(Serialize)]
struct ApplyCommandReport {
    schema: u32,
    command: CommandName,
    canonical_root: PathBuf,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspaces_root: Option<PathBuf>,
    diff: DiffResult,
    plan: CheckoutPlan,
    apply: ApplyReport,
}

pub fn run(command: &Command, system: &mut impl System) -> Result<Status, Failure> {
    match command {
        Command::Status(args) => run_status(args, CommandName::CheckoutsStatus, false, system),
        Command::Verify(args) => run_status(args, CommandName::CheckoutsVerify, true, system),
        Command::Plan(args) => run_plan(args, system),
        Command::Apply(args) => run_apply(args, system),
    }
}

struct ResolvedLayout {
    canonical_root: PathBuf,
    workspaces_root: Option<PathBuf>,
    views_symlink: Option<PathBuf>,
    ssh_aliases: BTreeMap<String, String>,
}

fn resolve_layout(
    system: &mut impl System,
    catalog_args: &CatalogArgs,
    code_symlink: Option<&Path>,
) -> Result<ResolvedLayout, Failure> {
    let cli_aliases = parse_ssh_aliases(&catalog_args.ssh_aliases)?;
    let cfg = LayoutConfig::load(
        system,
        &LayoutOverrides {
            repos_root: catalog_args.root.as_deref(),
            workspaces_root: catalog_args.workspaces_root.as_deref(),
            views_symlink: code_symlink,
            ssh_aliases: Some(&cli_aliases),
        },
    )?;
    let canonical_root = cfg.repos_root.ok_or_else(|| {
        Failure::unreadable(
            "no repositories root configured; pass --repos-root <dir>, set GIT_WORKTREE_MANAGER__REPOS_ROOT, or set repos-root in config.yaml",
        )
    })?;
    Ok(ResolvedLayout {
        canonical_root,
        workspaces_root: cfg.workspaces_root,
        views_symlink: cfg.views_symlink,
        ssh_aliases: cfg.ssh_aliases,
    })
}

fn resolve_views_swap(
    views_symlink: Option<PathBuf>,
    code_target: Option<&Path>,
) -> Result<(Option<PathBuf>, Option<PathBuf>), Failure> {
    match code_target {
        Some(target) => {
            let link = views_symlink.ok_or_else(|| {
                Failure::unreadable(
                    "--code-target requires --code-symlink, GIT_WORKTREE_MANAGER__VIEWS_SYMLINK, or views-symlink in config.yaml",
                )
            })?;
            Ok((Some(link), Some(target.to_path_buf())))
        }
        None => Ok((None, None)),
    }
}

fn parse_ssh_aliases(raw: &[String]) -> Result<BTreeMap<String, String>, Failure> {
    let mut map = BTreeMap::new();
    for item in raw {
        let Some((alias, forge)) = item.split_once('=') else {
            return Err(Failure::unreadable(format!(
                "invalid --ssh-alias '{item}'; expected alias=fqdn"
            )));
        };
        let alias = alias.trim().to_ascii_lowercase();
        let forge = forge.trim().to_ascii_lowercase();
        if alias.is_empty() || forge.is_empty() {
            return Err(Failure::unreadable(format!(
                "invalid --ssh-alias '{item}'; alias and fqdn must be non-empty"
            )));
        }
        map.insert(alias, forge);
    }
    Ok(map)
}

fn load_catalog(system: &impl System, path: &Path) -> Result<Catalog, Failure> {
    let bytes = system.read_file(path)?.ok_or_else(|| {
        Failure::unreadable(format!("{}: catalog file not found", path.display()))
    })?;
    Catalog::parse(&bytes)
}

fn run_status(
    args: &StatusArgs,
    command: CommandName,
    fail_on_drift: bool,
    system: &mut impl System,
) -> Result<Status, Failure> {
    let ResolvedLayout {
        canonical_root,
        workspaces_root,
        ssh_aliases,
        ..
    } = resolve_layout(system, &args.catalog, None)?;
    let catalog = load_catalog(system, &args.catalog.catalog)?;
    let observed = observe_checkouts_with_aliases(
        system,
        &canonical_root,
        workspaces_root.as_deref(),
        &args.catalog.legacy_roots,
        &ssh_aliases,
    )?;
    let diff_result = diff(&catalog, &observed);
    let clean = diff_result.is_clean();

    match args.format.effective_format() {
        Format::Json => {
            let report = StatusReport {
                schema: SCHEMA,
                command,
                canonical_root,
                workspaces_root,
                observed,
                diff: diff_result,
            };
            print_json(system, &report)?;
        }
        Format::Text => {
            system.print(&render_diff_text(
                &canonical_root,
                workspaces_root.as_deref(),
                &diff_result,
            ))?;
        }
    }

    if fail_on_drift && !clean {
        Ok(Status::Failed)
    } else {
        Ok(Status::Done)
    }
}

struct PlanParams<'a> {
    catalog: &'a CatalogArgs,
    confirm_retire: bool,
    only_missing: bool,
    code_symlink: Option<&'a Path>,
    code_target: Option<&'a Path>,
}

struct PlannedCheckout {
    canonical_root: PathBuf,
    workspaces_root: Option<PathBuf>,
    observed: ObservedCheckouts,
    diff: DiffResult,
    plan: CheckoutPlan,
}

fn build_plan(
    system: &mut impl System,
    params: &PlanParams<'_>,
) -> Result<PlannedCheckout, Failure> {
    let ResolvedLayout {
        canonical_root,
        workspaces_root,
        views_symlink,
        ssh_aliases,
    } = resolve_layout(system, params.catalog, params.code_symlink)?;
    let (code_symlink, code_target) = resolve_views_swap(views_symlink, params.code_target)?;
    let catalog = load_catalog(system, &params.catalog.catalog)?;
    let observed = observe_checkouts_with_aliases(
        system,
        &canonical_root,
        workspaces_root.as_deref(),
        &params.catalog.legacy_roots,
        &ssh_aliases,
    )?;
    let diff_result = diff(&catalog, &observed);
    let options = PlanOptions {
        workspaces_root: workspaces_root.clone(),
        backup_root: names::backup_root(system.environment()),
        confirm_retire: params.confirm_retire,
        only_missing: params.only_missing,
        code_symlink,
        code_target,
    };
    let planned = plan(&diff_result, &observed, &options);
    Ok(PlannedCheckout {
        canonical_root,
        workspaces_root,
        observed,
        diff: diff_result,
        plan: planned,
    })
}

fn run_plan(args: &PlanArgs, system: &mut impl System) -> Result<Status, Failure> {
    let PlannedCheckout {
        canonical_root,
        workspaces_root,
        observed,
        diff: diff_result,
        plan: planned,
    } = build_plan(
        system,
        &PlanParams {
            catalog: &args.catalog,
            confirm_retire: args.confirm_retire,
            only_missing: args.only_missing,
            code_symlink: args.code_symlink.as_deref(),
            code_target: args.code_target.as_deref(),
        },
    )?;
    let preflight = validate_plan(system, &planned, &observed)?;

    if let Some(script_path) = &args.emit_script {
        let script = emit_script(&planned);
        system.write_executable(script_path, script.as_bytes())?;
    }

    let ok = preflight.ok && diff_result.conflicts.is_empty();
    match args.format.effective_format() {
        Format::Json => {
            let report = PlanReport {
                schema: SCHEMA,
                command: CommandName::CheckoutsPlan,
                canonical_root,
                workspaces_root,
                diff: diff_result,
                plan: planned,
                preflight,
                emitted_script: args.emit_script.clone(),
            };
            print_json(system, &report)?;
        }
        Format::Text => {
            let mut text =
                render_diff_text(&canonical_root, workspaces_root.as_deref(), &diff_result);
            let _ = writeln!(text, "Planned operations: {}", planned.operations.len());
            for op in &planned.operations {
                let _ = writeln!(text, "  - {}", op.id);
            }
            if !preflight.ok {
                let _ = writeln!(text, "Preflight issues: {}", preflight.issues.len());
                for issue in &preflight.issues {
                    let _ = writeln!(text, "  ! [{}] {}", issue.op_id, issue.detail);
                }
            }
            if let Some(script_path) = &args.emit_script {
                let _ = writeln!(text, "Emitted script: {}", script_path.display());
            }
            system.print(&text)?;
        }
    }

    Ok(if ok { Status::Done } else { Status::Failed })
}

fn run_apply(args: &ApplyArgs, system: &mut impl System) -> Result<Status, Failure> {
    let PlannedCheckout {
        canonical_root,
        workspaces_root,
        observed,
        diff: diff_result,
        plan: planned,
    } = build_plan(
        system,
        &PlanParams {
            catalog: &args.catalog,
            confirm_retire: args.confirm_retire,
            only_missing: args.only_missing,
            code_symlink: args.code_symlink.as_deref(),
            code_target: args.code_target.as_deref(),
        },
    )?;
    let registry = TrustRegistry::default_adapters();
    let apply_report = apply_plan(system, &planned, &observed, &registry, args.dry_run.dry_run)?;
    let succeeded = apply_report.succeeded() && diff_result.conflicts.is_empty();

    match args.format.effective_format() {
        Format::Json => {
            let report = ApplyCommandReport {
                schema: SCHEMA,
                command: CommandName::CheckoutsApply,
                canonical_root,
                workspaces_root,
                diff: diff_result,
                plan: planned,
                apply: apply_report,
            };
            print_json(system, &report)?;
        }
        Format::Text => {
            let mut text =
                render_diff_text(&canonical_root, workspaces_root.as_deref(), &diff_result);
            if !apply_report.preflight.ok {
                let _ = writeln!(
                    text,
                    "Preflight failed ({} issue(s)):",
                    apply_report.preflight.issues.len()
                );
                for issue in &apply_report.preflight.issues {
                    let _ = writeln!(text, "  ! [{}] {}", issue.op_id, issue.detail);
                }
            } else {
                for res in &apply_report.results {
                    let tag = match res.outcome {
                        OpOutcome::Planned => "planned",
                        OpOutcome::Applied => "applied",
                        OpOutcome::AlreadySatisfied => "already-satisfied",
                        OpOutcome::Failed => "failed",
                    };
                    match &res.detail {
                        Some(detail) => {
                            let _ = writeln!(text, "  [{tag}] {}: {detail}", res.op_id);
                        }
                        None => {
                            let _ = writeln!(text, "  [{tag}] {}", res.op_id);
                        }
                    }
                }
            }
            system.print(&text)?;
        }
    }

    Ok(if succeeded {
        Status::Done
    } else {
        Status::Failed
    })
}

fn render_diff_text(
    canonical_root: &Path,
    workspaces_root: Option<&Path>,
    diff_result: &DiffResult,
) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "Canonical root: {}", canonical_root.display());
    if let Some(ws) = workspaces_root {
        let _ = writeln!(out, "Workspaces root: {}", ws.display());
    }
    for delta in &diff_result.deltas {
        let label = delta
            .id
            .as_ref()
            .map(ToString::to_string)
            .or_else(|| {
                delta
                    .observed_path
                    .as_ref()
                    .map(|p| p.display().to_string())
            })
            .unwrap_or_else(|| "<unknown>".to_owned());
        let kind = match delta.kind {
            DeltaKind::InSync => "in-sync",
            DeltaKind::Missing => "missing",
            DeltaKind::Misplaced => "misplaced",
            DeltaKind::RemoteDrift => "remote-drift",
            DeltaKind::ArchivedPresent => "archived-present",
            DeltaKind::Unmanaged => "unmanaged",
        };
        let _ = writeln!(out, "  [{kind}] {label}");
    }
    for conflict in &diff_result.conflicts {
        match conflict {
            Conflict::DuplicateCheckouts { id, paths } => {
                let joined: Vec<String> = paths.iter().map(|p| p.display().to_string()).collect();
                let _ = writeln!(out, "  [conflict:duplicate] {id}: {}", joined.join(", "));
            }
            Conflict::AmbiguousMatch { path, candidates } => {
                let joined: Vec<String> = candidates.iter().map(ToString::to_string).collect();
                let _ = writeln!(
                    out,
                    "  [conflict:ambiguous] {}: {}",
                    path.display(),
                    joined.join(", ")
                );
            }
            Conflict::MissingLocalCheckout { id, canonical_path } => {
                let _ = writeln!(
                    out,
                    "  [conflict:missing-local] {id}: expected at {} (no remote to clone)",
                    canonical_path.display()
                );
            }
        }
    }
    out
}
