//! The command line: every command, long options only (except `status -C`
//! matching `git -C`), and no abbreviations. Each command's own arguments are
//! in its module under `commands`; the options several share are here.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{ArgAction, Args, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use crate::commands::{self, Status};
use crate::model::ids::CommandName;
use crate::names::PROGRAM;
use crate::system::{Failure, System};

#[derive(Parser, Debug)]
#[command(
    name = PROGRAM,
    version,
    about = format!("{PROGRAM}: {}.", env!("CARGO_PKG_DESCRIPTION")),
    after_help = "Every command that changes anything acts unless given --dry-run, under which \
                  it changes nothing and prints what it would do. Exit status: 0 done, 1 failed, \
                  2 bad usage, 3 kept (finish or clean left its target, with the reasons \
                  printed).",
    disable_version_flag = true,
    disable_help_subcommand = true,
    subcommand_value_name = "command",
)]
struct Cli {
    /// Print the version and exit
    #[arg(long, action = ArgAction::Version)]
    version: Option<bool>,

    #[command(subcommand)]
    command: Command,
}

/// Every command of the program.
#[derive(Subcommand, Debug)]
pub enum Command {
    /// Print the plan for every worktree and local branch, and change nothing
    Status(commands::status::Args),
    /// Carry the plan out
    Sweep(commands::sweep::Args),
    /// Create a linked worktree on a new branch and lock it in one step
    New(commands::new::Args),
    /// Lock the current or named worktree for this worker
    Claim(commands::claim::Args),
    /// Unlock a worktree and print its verdict for the next sweep
    Release(commands::release::Args),
    /// Remove one worktree and its branch now, or say why not
    Finish(commands::finish::Args),
    /// Recreate a deleted branch from its local archive or log
    Recover(commands::recover::Args),
    /// Build a throwaway merge preview on preview/<name> without touching an index
    Preview(commands::preview::Args),
    /// Report or apply branch tidying: delete merged branches and rebase clean ones
    Branches(commands::branches::Args),
    /// Observe, plan, apply, and verify canonical local checkouts against a catalog
    #[command(subcommand)]
    Checkouts(commands::checkouts::Command),
    /// Write, verify, list and restore archives in the local backup
    #[command(subcommand)]
    Archive(commands::archive::Command),
    /// Delete a worktree's build output, inside it and under the build root
    Clean(commands::clean::Args),
    /// Print the build root's export lines and ensure hooks, local config and backstop sweep
    Env(commands::env::Args),
    /// Copy settings into a new worktree and allow its .envrc
    Provision(commands::provision::Args),
    /// Print the disk floors, each volume's free space and its state
    Disk(commands::disk::Args),
    /// Inspect and validate layered YAML configuration and shipped defaults
    #[command(subcommand)]
    Config(commands::config::Command),
    /// Print the rules, each with its id
    Rules(commands::rules::Args),
    /// Print the facts the plan is made from, for debugging; its shape may move
    Facts(commands::facts::Args),
    /// Warn or block when running in the main checkout instead of a linked worktree
    Guard(commands::guard::Args),
    /// git's hooks and agent tool hooks
    #[command(subcommand, alias = "hooks")]
    Hook(commands::hook::Command),
}

impl Command {
    /// The command's name, as its report or error gives it.
    pub fn name(&self) -> CommandName {
        use commands::archive::Command as Archive;
        match self {
            Self::Status(_) => CommandName::Status,
            Self::Sweep(_) => CommandName::Sweep,
            Self::New(_) => CommandName::New,
            Self::Claim(_) => CommandName::Claim,
            Self::Release(_) => CommandName::Release,
            Self::Finish(_) => CommandName::Finish,
            Self::Recover(_) => CommandName::Recover,
            Self::Preview(_) => CommandName::Preview,
            Self::Branches(_) => CommandName::Branches,
            Self::Checkouts(commands::checkouts::Command::Status(_)) => {
                CommandName::CheckoutsStatus
            }
            Self::Checkouts(commands::checkouts::Command::Plan(_)) => CommandName::CheckoutsPlan,
            Self::Checkouts(commands::checkouts::Command::Apply(_)) => CommandName::CheckoutsApply,
            Self::Checkouts(commands::checkouts::Command::Verify(_)) => {
                CommandName::CheckoutsVerify
            }
            Self::Archive(Archive::Write(_)) => CommandName::ArchiveWrite,
            Self::Archive(Archive::Verify(_)) => CommandName::ArchiveVerify,
            Self::Archive(Archive::List(_)) => CommandName::ArchiveList,
            Self::Archive(Archive::Restore(_)) => CommandName::ArchiveRestore,
            Self::Clean(_) => CommandName::Clean,
            Self::Env(_) => CommandName::Env,
            Self::Provision(_) => CommandName::Provision,
            Self::Disk(_) => CommandName::Disk,
            Self::Config(commands::config::Command::Show(_)) => CommandName::ConfigShow,
            Self::Config(commands::config::Command::Check(_)) => CommandName::ConfigCheck,
            Self::Config(commands::config::Command::PrintDefault) => {
                CommandName::ConfigPrintDefault
            }
            Self::Rules(_) => CommandName::Rules,
            Self::Facts(_) => CommandName::Facts,
            Self::Guard(_) => CommandName::Guard,
            Self::Hook(commands::hook::Command::ReferenceTransaction(_)) => CommandName::Hook,
            Self::Hook(commands::hook::Command::PostCheckout(_)) => CommandName::HookPostCheckout,
            Self::Hook(commands::hook::Command::PostRewrite(_)) => CommandName::HookPostRewrite,
            Self::Hook(commands::hook::Command::Install(_)) => CommandName::HookInstall,
            Self::Hook(commands::hook::Command::Uninstall(_)) => CommandName::HookUninstall,
            Self::Hook(commands::hook::Command::PreToolUse(_)) => CommandName::HookPreToolUse,
            Self::Hook(commands::hook::Command::SessionStart) => CommandName::HookSessionStart,
            Self::Hook(commands::hook::Command::SubagentStop) => CommandName::HookSubagentStop,
        }
    }

    /// Whether it was given `--format json` or `--json`.
    pub fn json(&self) -> bool {
        use commands::archive::Command as Archive;
        let format = match self {
            Self::Status(args) => return args.format.is_json(),
            Self::Sweep(args) => return args.format.is_json(),
            Self::Branches(args) => return args.format.is_json(),
            Self::Checkouts(commands::checkouts::Command::Status(args)) => &args.format,
            Self::Checkouts(commands::checkouts::Command::Plan(args)) => &args.format,
            Self::Checkouts(commands::checkouts::Command::Apply(args)) => &args.format,
            Self::Checkouts(commands::checkouts::Command::Verify(args)) => &args.format,
            Self::Hook(commands::hook::Command::Install(args)) => &args.format,
            Self::Hook(commands::hook::Command::Uninstall(args)) => &args.format,
            Self::Hook(_) => return false,
            Self::New(args) => &args.format,
            Self::Claim(args) => &args.format,
            Self::Release(args) => &args.format,
            Self::Finish(args) => &args.format,
            Self::Recover(args) => &args.format,
            Self::Preview(args) => &args.format,
            Self::Archive(Archive::Write(args)) => &args.format,
            Self::Archive(Archive::Verify(args)) => &args.format,
            Self::Archive(Archive::List(args)) => &args.format,
            Self::Archive(Archive::Restore(args)) => &args.format,
            Self::Clean(args) => &args.format,
            Self::Env(args) => &args.format,
            Self::Provision(args) => &args.format,
            Self::Disk(args) => &args.format,
            Self::Config(commands::config::Command::Show(args)) => &args.format,
            Self::Config(commands::config::Command::Check(args)) => &args.format,
            Self::Config(commands::config::Command::PrintDefault) => return false,
            Self::Rules(args) => &args.format,
            Self::Facts(args) => &args.format,
            Self::Guard(args) => &args.format,
        };
        format.is_json()
    }
}

// Options several commands share ----------------------------------------------

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Format {
    #[default]
    Text,
    Json,
}

/// The formats of the commands that print a sweep's report.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum ReportFormat {
    #[default]
    Text,
    Json,
    Markdown,
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub struct FormatArg {
    /// How to print it
    #[arg(long, value_enum, value_name = "format", default_value_t)]
    pub format: Format,
    /// Print as JSON (shorthand for --format json)
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
}

impl FormatArg {
    /// Returns the effective format after resolving `--json` over `--format`.
    #[must_use]
    pub fn effective_format(&self) -> Format {
        if self.json { Format::Json } else { self.format }
    }

    /// Whether JSON output was requested via `--json` or `--format json`.
    #[must_use]
    pub fn is_json(&self) -> bool {
        self.effective_format() == Format::Json
    }
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub struct ReportFormatArg {
    /// How to print it
    #[arg(long, value_enum, value_name = "format", default_value_t)]
    pub format: ReportFormat,
    /// Print as JSON (shorthand for --format json)
    #[arg(long, conflicts_with = "format")]
    pub json: bool,
}

impl ReportFormatArg {
    /// Returns the effective report format after resolving `--json` over `--format`.
    #[must_use]
    pub fn effective_format(&self) -> ReportFormat {
        if self.json {
            ReportFormat::Json
        } else {
            self.format
        }
    }

    /// Whether JSON output was requested via `--json` or `--format json`.
    #[must_use]
    pub fn is_json(&self) -> bool {
        self.effective_format() == ReportFormat::Json
    }
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub struct DryRunArg {
    /// Change nothing, and print what would be done
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub struct RepositoryArg {
    /// The repository's checkout (default: the one the command runs in)
    #[arg(long, value_name = "checkout")]
    pub repository: Option<PathBuf>,
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub struct RepositoriesArg {
    /// A JSON array of {"path", "default_branch"}, one per repository
    #[arg(long, value_name = "file", conflicts_with = "repository")]
    pub repositories: Option<PathBuf>,
    /// The folder the manifest's relative paths are read against
    #[arg(long, value_name = "dir", requires = "repositories")]
    pub root: Option<PathBuf>,
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub struct DefaultBranchArg {
    /// The default branch when refs/remotes/origin/HEAD names none
    #[arg(long, value_name = "branch")]
    pub default_branch: Option<String>,
}

#[derive(Args, Clone, Debug, PartialEq, Eq)]
pub struct SizeArg {
    /// Measure each worktree's bytes on disk
    #[arg(long)]
    pub size: bool,
}

// Parsing and running -------------------------------------------------------------

/// The command line's definition. Every command and subcommand lets a
/// repeated option keep its last value, and takes `--help` with no `-h`
/// and no `help` subcommand, so every option is long.
pub fn definition() -> clap::Command {
    fn long_only(command: clap::Command) -> clap::Command {
        command
            .args_override_self(true)
            .disable_help_flag(true)
            .disable_help_subcommand(true)
            .arg(
                clap::Arg::new("help")
                    .long("help")
                    .help("Print help")
                    .action(ArgAction::Help),
            )
            .mut_subcommands(long_only)
    }
    long_only(Cli::command())
}

/// The command `args` names, the program's name first.
pub fn parse(args: impl IntoIterator<Item = OsString>) -> Result<Command, clap::Error> {
    let matches = definition().try_get_matches_from(args)?;
    Cli::from_arg_matches(&matches).map(|cli| cli.command)
}

fn dispatch(command: &Command, system: &mut impl System) -> Result<Status, Failure> {
    match command {
        Command::Status(args) => commands::status::run(args, system),
        Command::Sweep(args) => commands::sweep::run(args, system),
        Command::New(args) => commands::new::run(args, system),
        Command::Claim(args) => commands::claim::run(args, system),
        Command::Release(args) => commands::release::run(args, system),
        Command::Finish(args) => commands::finish::run(args, system),
        Command::Recover(args) => commands::recover::run(args, system),
        Command::Preview(args) => commands::preview::run(args, system),
        Command::Branches(args) => commands::branches::run(args, system),
        Command::Checkouts(command) => commands::checkouts::run(command, system),
        Command::Archive(command) => commands::archive::run(command, system),
        Command::Clean(args) => commands::clean::run(args, system),
        Command::Env(args) => commands::env::run(args, system),
        Command::Provision(args) => commands::provision::run(args, system),
        Command::Disk(args) => commands::disk::run(args, system),
        Command::Config(command) => commands::config::run(command, system),
        Command::Rules(args) => commands::rules::run(args, system),
        Command::Facts(args) => commands::facts::run(args, system),
        Command::Guard(args) => commands::guard::run(args, system),
        Command::Hook(command) => commands::hook::run(command, system),
    }
}

/// Runs the command `args` names on `system`, and returns its exit status.
pub fn run(args: impl IntoIterator<Item = OsString>, system: &mut impl System) -> Status {
    match parse(args) {
        Ok(command) => dispatch(&command, system).unwrap_or_else(|failure| {
            commands::failed(system, command.name(), command.json(), &failure)
        }),
        // Usage errors go to standard error with clap's own wording.
        Err(error) if error.use_stderr() => {
            let _ = error.print();
            Status::Usage
        }
        // `--help` and `--version` go to standard output and succeed.
        Err(help) => match system.print(&help.render().to_string()) {
            Ok(()) => Status::Done,
            Err(failure) => {
                system.warn(&failure.detail);
                Status::Failed
            }
        },
    }
}

#[cfg(test)]
mod tests;
