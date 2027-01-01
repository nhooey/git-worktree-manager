//! `status`: the plan, changing nothing; `sweep --dry-run` by another name.

use std::path::PathBuf;

use crate::cli::{
    DefaultBranchArg, ReportFormat, ReportFormatArg, RepositoriesArg, RepositoryArg, SizeArg,
};
use crate::commands::{Status, print_json};
use crate::model::ids::CommandName;
use crate::names::PROGRAM;
use crate::render;
use crate::sweep::{self, Request};
use crate::system::{Failure, System};
use crate::triage;

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
#[command(after_help = format!(
    "A name that matches no worktree or branch is bad usage, and exits 2.\n\n\
     Example: {PROGRAM} status --format markdown fix"
))]
pub struct Args {
    /// Worktrees or branches to narrow the output to, each by its path,
    /// its folder's name or its branch's name (default: all)
    #[arg(value_name = "worktree-or-branch")]
    pub targets: Vec<String>,
    /// The repository's checkout (default: the one the command runs in)
    #[arg(short = 'C', long, value_name = "checkout")]
    pub repository: Option<PathBuf>,
    /// Compact triage view of non-main linked worktrees grouped by reason,
    /// with ahead/behind vs origin/<default>
    #[arg(long, visible_alias = "linked")]
    pub triage: bool,
    #[command(flatten)]
    pub repositories: RepositoriesArg,
    #[command(flatten)]
    pub default_branch: DefaultBranchArg,
    #[command(flatten)]
    pub size: SizeArg,
    #[command(flatten)]
    pub format: ReportFormatArg,
}

/// Prints the dry run's report, and exits 1 when a repository couldn't be
/// read, after the others are reported.
pub fn run(args: &Args, system: &mut impl System) -> Result<Status, Failure> {
    let repo_arg = RepositoryArg {
        repository: args.repository.clone(),
    };
    let request = Request {
        command: CommandName::Status,
        source: sweep::source(&repo_arg, &args.repositories),
        default_branch: args.default_branch.default_branch.as_deref(),
        size: args.size.size,
        distances: args.triage,
        unlock_merged: false,
        names: &args.targets,
    };
    let run = sweep::dry_run(system, &request)?;
    run.warnings.iter().for_each(|warning| system.warn(warning));
    if !run.unmatched.is_empty() {
        run.unmatched
            .iter()
            .for_each(|name| system.warn(&format!("{name} names no worktree or branch")));
        return Ok(Status::Usage);
    }
    if args.triage {
        let triaged = triage::build(&run.report, &run.distances);
        match args.format.effective_format() {
            ReportFormat::Text => system.print(&triage::render_text(&triaged)),
            ReportFormat::Json => print_json(system, &triaged),
            ReportFormat::Markdown => system.print(&triage::render_markdown(&triaged)),
        }?;
    } else {
        match args.format.effective_format() {
            ReportFormat::Text => system.print(&render::text(&run.report)),
            ReportFormat::Json => print_json(system, &run.report),
            ReportFormat::Markdown => system.print(&render::markdown(&run.report)),
        }?;
    }
    let unreadable: Vec<String> = sweep::unreadable(&run.report)
        .map(|problem| problem.detail.clone())
        .collect();
    unreadable.iter().for_each(|detail| system.warn(detail));
    Ok(if unreadable.is_empty() {
        Status::Done
    } else {
        Status::Failed
    })
}
