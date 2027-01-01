//! `sweep`: the plan carried out, under the sweep's lock.

use crate::cli::{
    DefaultBranchArg, DryRunArg, ReportFormat, ReportFormatArg, RepositoriesArg, RepositoryArg,
    SizeArg,
};
use crate::commands::{Status, print_json};
use crate::model::ids::CommandName;
use crate::model::settings::Unattended;
use crate::names::SettingKey;
use crate::render;
use crate::sweep::{self, Request};
use crate::system::{Failure, System};

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct Args {
    #[arg(long, help = format!(
        "Act only where the repository's {} is {}, else plan; the hook passes it",
        SettingKey::Unattended.config_key(),
        Unattended::Sweep,
    ))]
    pub unattended: bool,
    /// Start an unattended sweep detached when last-sweep.json is absent or
    /// over an hour old, and print one attention line when anything waits
    #[arg(long, conflicts_with_all = ["unattended", "notice", "dry_run", "repositories", "size"])]
    pub backstop: bool,
    /// Print one attention line from last-sweep.json when anything waits,
    /// without scanning git or starting a sweep
    #[arg(long, conflicts_with_all = ["unattended", "backstop", "dry_run", "repositories", "size"])]
    pub notice: bool,
    /// Release stale locks on already-merged, clean, idle linked worktrees
    /// so post-merge locked worktrees sweep in one pass (never unlocks a lock
    /// whose named PID is still alive)
    #[arg(long, conflicts_with_all = ["unattended", "backstop", "notice"])]
    pub unlock_merged: bool,
    #[command(flatten)]
    pub dry_run: DryRunArg,
    #[command(flatten)]
    pub repository: RepositoryArg,
    #[command(flatten)]
    pub repositories: RepositoriesArg,
    #[command(flatten)]
    pub default_branch: DefaultBranchArg,
    #[command(flatten)]
    pub size: SizeArg,
    #[command(flatten)]
    pub format: ReportFormatArg,
}

/// Sweeps, or under `--dry-run` plans, and prints the report. Exits 1
/// when a repository couldn't be read, a step failed or an archive failed
/// its compare, after the others are swept.
pub fn run(args: &Args, system: &mut impl System) -> Result<Status, Failure> {
    if args.backstop {
        sweep::backstop::run(system, args.repository.repository.as_deref())?;
        return Ok(Status::Done);
    }
    if args.notice {
        sweep::backstop::notice(system, args.repository.repository.as_deref())?;
        return Ok(Status::Done);
    }
    let request = Request {
        command: CommandName::Sweep,
        source: sweep::source(&args.repository, &args.repositories),
        default_branch: args.default_branch.default_branch.as_deref(),
        size: args.size.size,
        distances: false,
        unlock_merged: args.unlock_merged,
        names: &[],
    };
    let run = match args.dry_run.dry_run {
        true => sweep::dry_run(system, &request)?,
        false => sweep::sweep(system, &request, args.unattended)?,
    };
    run.warnings.iter().for_each(|warning| system.warn(warning));
    match args.format.effective_format() {
        ReportFormat::Text => system.print(&render::text(&run.report)),
        ReportFormat::Json => print_json(system, &run.report),
        ReportFormat::Markdown => system.print(&render::markdown(&run.report)),
    }?;
    sweep::unreadable(&run.report)
        .map(|problem| problem.detail.clone())
        .collect::<Vec<String>>()
        .iter()
        .for_each(|detail| system.warn(detail));
    Ok(match sweep::failed(&run.report) {
        true => Status::Failed,
        false => Status::Done,
    })
}
