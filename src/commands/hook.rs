//! `hook`: git's hooks (`reference-transaction`, `post-checkout`,
//! `post-rewrite`), their installer (`install`, `uninstall`), and coding-agent
//! lifecycle hooks (`pre-tool-use`, `session-start`, `subagent-stop`).
//!
//! Git's three hook subcommands always exit 0 and print nothing on standard
//! output: a failure is said on standard error, and git goes on. They open no
//! repository through gitoxide and run no `git`.
//! Agent hook subcommands always exit 0 and fail open; `session-start` and
//! `subagent-stop` log failures to `hooks.log` without writing to stderr.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::build_root;
use crate::cli::{DefaultBranchArg, DryRunArg, Format, FormatArg, RepositoryArg};
use crate::commands::release::ReleaseDecision;
use crate::commands::{Status, print_json};
use crate::config::{LayoutConfig, LayoutOverrides};
use crate::hook::install::{self, Existing, GcRootAction, InstallAction, UninstallAction};
use crate::hook::{self, COMMITTED, HookKind};
use crate::locate::{self, Reach};
use crate::model::event::{Event, EventKind};
use crate::model::ids::{CommandName, DefaultSource};
use crate::model::report::SCHEMA;
use crate::names::{self, EVENTS_FILE, PROGRAM, Variable};
use crate::read;
use crate::system::{self, Failure, FileKind, System};
use crate::targets::{Source, targets};

#[derive(clap::Subcommand, Clone, Debug, PartialEq, Eq)]
#[command(subcommand_value_name = "hook")]
pub enum Command {
    /// Log each committed ref change, and start `sweep --unattended` when
    /// the default branch's ref is among them
    ReferenceTransaction(ReferenceTransactionArgs),
    /// Log a checkout, or a worktree-add when old is all zeros in a linked worktree
    PostCheckout(PostCheckoutArgs),
    /// Log each old-to-new commit pair replaced by an amend or rebase
    PostRewrite(PostRewriteArgs),
    /// Install the three git hook shims into the repository's hooks folder
    Install(InstallArgs),
    /// Remove only the git hook shims installed by this program
    Uninstall(UninstallArgs),
    /// Evaluate an agent PreToolUse payload on stdin and allow file tools targeting the active workspace's linked worktree or owning repo
    PreToolUse(PreToolUseArgs),
    /// Surface the last sweep's attention notice once per day per repository for an agent SessionStart hook
    SessionStart,
    /// Release a stopped Claude Code subagent's own worktree lock for a SubagentStop hook
    SubagentStop,
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct ReferenceTransactionArgs {
    /// The transaction's state, as git passes it: preparing, prepared,
    /// committed or aborted
    #[arg(value_name = "state")]
    pub state: String,
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct PostCheckoutArgs {
    /// The previous HEAD object name (all zeros on `git worktree add`)
    #[arg(value_name = "old")]
    pub old: String,
    /// The new HEAD object name
    #[arg(value_name = "new")]
    pub new: String,
    /// 1 for a branch or worktree checkout, 0 for a file checkout
    #[arg(value_name = "flag")]
    pub flag: String,
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct PostRewriteArgs {
    /// The command that rewrote commits, such as amend or rebase
    #[arg(value_name = "cause")]
    pub cause: String,
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct InstallArgs {
    #[command(flatten)]
    pub repository: RepositoryArg,
    #[command(flatten)]
    pub default_branch: DefaultBranchArg,
    #[command(flatten)]
    pub dry_run: DryRunArg,
    #[command(flatten)]
    pub format: FormatArg,
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq, Default)]
pub struct PreToolUseArgs {
    /// Canonical repositories root (overrides GIT_WORKTREE_MANAGER__REPOS_ROOT / config.yaml)
    #[arg(long = "repos-root", alias = "root", value_name = "dir")]
    pub repos_root: Option<PathBuf>,
    /// Linked workspaces root (overrides GIT_WORKTREE_MANAGER__WORKSPACES_ROOT / config.yaml)
    #[arg(long = "workspaces-root", value_name = "dir")]
    pub workspaces_root: Option<PathBuf>,
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct UninstallArgs {
    #[command(flatten)]
    pub repository: RepositoryArg,
    #[command(flatten)]
    pub dry_run: DryRunArg,
    #[command(flatten)]
    pub format: FormatArg,
}

string_enum! {
    /// What became of one hook file or the indirect GC root.
    pub enum HookOutcome {
        Installed => "installed",
        Updated => "updated",
        Removed => "removed",
        Unchanged => "unchanged",
        Planned => "planned",
        Skipped => "skipped",
        Refused => "refused",
        Failed => "failed",
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct HookReport {
    pub hook: HookKind,
    pub path: PathBuf,
    pub outcome: HookOutcome,
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct GcRootReport {
    pub path: PathBuf,
    pub outcome: HookOutcome,
    pub detail: String,
}

/// What `hook install --format json` and `hook uninstall --format json` print.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub schema: u32,
    pub command: CommandName,
    pub dry_run: bool,
    pub hooks_dir: PathBuf,
    pub hooks: Vec<HookReport>,
    pub gc_root: GcRootReport,
}

/// The report as text, one line per hook and one for the GC root.
pub fn render(report: &Report) -> String {
    report
        .hooks
        .iter()
        .map(|entry| format!("{}: {}: {}\n", entry.hook, entry.outcome, entry.detail))
        .chain([format!(
            "gc-root: {}: {}\n",
            report.gc_root.outcome, report.gc_root.detail
        )])
        .collect()
}

pub fn run(command: &Command, system: &mut impl System) -> Result<Status, Failure> {
    match command {
        Command::ReferenceTransaction(args) if args.state == COMMITTED => {
            committed(system)
                .into_iter()
                .for_each(|failure| system.warn(&failure.detail));
            Ok(Status::Done)
        }
        Command::ReferenceTransaction(_) => Ok(Status::Done),
        Command::PostCheckout(args) => {
            if let Err(failure) = post_checkout(args, system) {
                system.warn(&failure.detail);
            }
            Ok(Status::Done)
        }
        Command::PostRewrite(args) => {
            post_rewrite(args, system)
                .into_iter()
                .for_each(|failure| system.warn(&failure.detail));
            Ok(Status::Done)
        }
        Command::Install(args) => run_install(args, system),
        Command::Uninstall(args) => run_uninstall(args, system),
        Command::PreToolUse(args) => {
            pre_tool_use(args, system);
            Ok(Status::Done)
        }
        Command::SessionStart => {
            session_start(system);
            Ok(Status::Done)
        }
        Command::SubagentStop => {
            subagent_stop(system);
            Ok(Status::Done)
        }
    }
}

// agent lifecycle hooks -------------------------------------------------------

fn log_hook_failure(system: &mut impl System, hook_name: &str, detail: &str) {
    let Some(log_path) = names::hooks_log_file(system.environment()) else {
        return;
    };
    let line = hook::envelope::format_hook_log_line(system.now(), hook_name, detail);
    let _ = system.append(&log_path, line.as_bytes());
}

fn append_hook_event(
    system: &mut impl System,
    common_dir: &Path,
    kind: EventKind,
) -> Result<(), Failure> {
    let Some(state) = names::state_dir(system.environment(), common_dir) else {
        return Ok(());
    };
    let log = state.join(EVENTS_FILE);
    let event = Event {
        time: system.now(),
        pid: system.pid(),
        kind,
    };
    let line = serde_json::to_string(&event)
        .map_err(|error| Failure::step_failed(format!("could not serialise event: {error}")))?;
    system.append(&log, format!("{line}\n").as_bytes())
}

fn pre_tool_use(args: &PreToolUseArgs, system: &mut impl System) {
    let Ok(input) = system.stdin() else {
        return;
    };
    let layout = LayoutConfig::load_silent(
        system,
        &LayoutOverrides {
            repos_root: args.repos_root.as_deref(),
            workspaces_root: args.workspaces_root.as_deref(),
            ..LayoutOverrides::default()
        },
    )
    .unwrap_or_default();
    if let Some(output) = hook::pre_tool_use::evaluate_envelope_with_roots(
        &input,
        system,
        layout.repos_root.as_deref(),
        layout.workspaces_root.as_deref(),
    ) {
        let _ = system.print(&output);
    }
}

fn session_start(system: &mut impl System) {
    if let Err(failure) = run_session_start(system) {
        log_hook_failure(system, hook::envelope::SESSION_START_EVENT, &failure.detail);
    }
}

fn run_session_start(system: &mut impl System) -> Result<(), Failure> {
    let input = system.stdin()?;
    let Some(payload) = hook::session_start::parse_event(&input) else {
        return Ok(());
    };
    let current_dir = system.current_dir()?;
    let target = hook::session_start::target_dir(&payload, &current_dir);
    let Some(located) = locate::locate(system, target, Reach::Upward)? else {
        return Ok(());
    };
    let today = hook::session_start::today_date(system.now(), &system.time_zone());
    let stamp = names::session_notice_stamp(system.environment(), &located.common_dir);
    if let Some(stamp_path) = stamp.as_deref() {
        let existing = system.read_file(stamp_path)?;
        if hook::session_start::already_reported(existing.as_deref(), &today) {
            return Ok(());
        }
    }
    let Some(notice) = crate::sweep::backstop::notice_for_common_dir(system, &located.common_dir)?
    else {
        return Ok(());
    };
    let output = hook::session_start::encode_notice(payload.style, &notice)?;
    system.print(&output)?;
    if let Some(stamp_path) = stamp.as_deref() {
        system.write_file(stamp_path, format!("{today}\n").as_bytes())?;
    }
    Ok(())
}

fn subagent_stop(system: &mut impl System) {
    if let Err(failure) = run_subagent_stop(system) {
        log_hook_failure(system, hook::envelope::SUBAGENT_STOP_EVENT, &failure.detail);
    }
}

fn run_subagent_stop(system: &mut impl System) -> Result<(), Failure> {
    let input = system.stdin()?;
    let Some(event) = hook::subagent_stop::parse_event(&input) else {
        return Ok(());
    };
    let cwd = match event.cwd {
        Some(dir) => dir,
        None => system.current_dir()?,
    };
    let Some(located) = locate::locate(system, &cwd, Reach::Upward)? else {
        return Ok(());
    };
    let Some(cwd_top) = located.worktree else {
        return Ok(());
    };
    let (main, registered) = read::worktree_locks(system, &located.common_dir)?;
    let resolved_candidates: Vec<PathBuf> =
        hook::subagent_stop::candidate_paths(&cwd_top, main.as_deref(), &event.agent_id)
            .into_iter()
            .filter_map(|candidate| system.real_path(&candidate).ok())
            .collect();
    let Some(matched) =
        hook::subagent_stop::resolve_agent_worktree(&resolved_candidates, &registered)
    else {
        return Ok(());
    };
    let ReleaseDecision::Unlock(previous_reason) =
        hook::subagent_stop::decide_unlock(matched, &event.agent_id)
    else {
        return Ok(());
    };
    let repo_dir = main.as_deref().unwrap_or(&located.common_dir);
    let done = system.git_act(
        repo_dir,
        &system::args([
            OsStr::new("worktree"),
            OsStr::new("unlock"),
            matched.path.as_os_str(),
        ]),
    )?;
    if !done.success() {
        return Err(Failure::step_failed(format!(
            "git worktree unlock {} exited {}: {}",
            matched.path.display(),
            done.code,
            done.stderr.trim()
        )));
    }
    append_hook_event(
        system,
        &located.common_dir,
        EventKind::LockRelease {
            worktree: matched.path.clone(),
            previous_reason: Some(previous_reason),
            by: Some(hook::envelope::SUBAGENT_STOP_EVENT.to_owned()),
        },
    )?;
    Ok(())
}

// reference-transaction -------------------------------------------------------

/// Logs the transaction's refs and starts the sweep, and returns what failed.
fn committed(system: &mut impl System) -> Vec<Failure> {
    let input = match system.stdin() {
        Ok(input) => input,
        Err(failure) => return vec![failure],
    };
    let environment = system.environment();
    let log = environment.var(&Variable::Log.name()).map(PathBuf::from);
    // A ref name that isn't UTF-8 is logged with U+FFFD in place of its
    // bad bytes, so two such refs can log one name; the rescue must not act
    // on a name holding U+FFFD.
    let hooked = hook::lines(
        &String::from_utf8_lossy(&input),
        environment.var(&Variable::DefaultRef.name()),
        system.now(),
        system.pid(),
    );
    let malformed = (hooked.malformed > 0).then(|| {
        Failure::unreadable(format!(
            "{} lines of standard input aren't <old> <new> <ref>, and weren't logged",
            hooked.malformed
        ))
    });
    let appended = append(system, log.as_deref(), &hooked.lines).err();
    let swept = hooked.sweep.then(|| start_sweep(system).err()).flatten();
    [malformed, appended, swept].into_iter().flatten().collect()
}

// post-checkout ---------------------------------------------------------------

/// Reads whether `worktree` is a linked worktree and its current branch from
/// `<worktree>/.git` and `HEAD`, without running `git`.
fn worktree_head(system: &impl System, worktree: &Path) -> Result<(bool, Option<String>), Failure> {
    let dot_git = worktree.join(".git");
    match system.metadata(&dot_git)?.map(|meta| meta.kind) {
        Some(FileKind::File) => {
            let Some(git_dir) = system
                .read_file(&dot_git)?
                .and_then(|bytes| hook::parse_gitdir(&bytes))
                .map(|target| worktree.join(target))
            else {
                return Ok((false, None));
            };
            let linked = system.metadata(&git_dir.join("commondir"))?.is_some();
            let branch = system
                .read_file(&git_dir.join("HEAD"))?
                .and_then(|bytes| hook::parse_head_branch(&bytes));
            Ok((linked, branch))
        }
        Some(FileKind::Dir) => {
            let branch = system
                .read_file(&dot_git.join("HEAD"))?
                .and_then(|bytes| hook::parse_head_branch(&bytes));
            Ok((false, branch))
        }
        Some(FileKind::Symlink | FileKind::Other) | None => Ok((false, None)),
    }
}

fn post_checkout(args: &PostCheckoutArgs, system: &mut impl System) -> Result<(), Failure> {
    let worktree = system.current_dir()?;
    let (linked, branch) = worktree_head(system, &worktree)?;
    let line = hook::checkout_line(hook::CheckoutContext {
        old: &args.old,
        new: &args.new,
        flag: &args.flag,
        worktree: &worktree,
        linked,
        branch,
        time: system.now(),
        pid: system.pid(),
    })
    .map_err(Failure::unreadable)?;
    let log = system
        .environment()
        .var(&Variable::Log.name())
        .map(PathBuf::from);
    append(system, log.as_deref(), &[line])
}

// post-rewrite ----------------------------------------------------------------

fn post_rewrite(args: &PostRewriteArgs, system: &mut impl System) -> Vec<Failure> {
    let input = match system.stdin() {
        Ok(input) => input,
        Err(failure) => return vec![failure],
    };
    let rewritten = hook::rewrite_lines(
        &args.cause,
        &String::from_utf8_lossy(&input),
        system.now(),
        system.pid(),
    );
    let malformed = (rewritten.malformed > 0).then(|| {
        Failure::unreadable(format!(
            "{} lines of standard input aren't <old> <new>, and weren't logged",
            rewritten.malformed
        ))
    });
    let log = system
        .environment()
        .var(&Variable::Log.name())
        .map(PathBuf::from);
    let appended = append(system, log.as_deref(), &rewritten.lines).err();
    [malformed, appended].into_iter().flatten().collect()
}

// Shared log-append & sweep helpers -------------------------------------------

/// Appends the lines to `log` in [`hook::writes`], opening it once.
fn append(system: &mut impl System, log: Option<&Path>, lines: &[String]) -> Result<(), Failure> {
    match (log, lines.is_empty()) {
        (_, true) => Ok(()),
        (None, false) => Err(Failure::unreadable(format!(
            "{} is unset, so {} events weren't logged",
            Variable::Log.name(),
            lines.len()
        ))),
        (Some(log), false) => {
            let writes = hook::writes(lines);
            let chunks: Vec<&[u8]> = writes.iter().map(String::as_bytes).collect();
            system.append_chunks(log, &chunks)
        }
    }
}

/// Starts `sweep --unattended` on the repository git runs the hook in,
/// detached, and doesn't wait. It runs in `/`, since git's folder is often
/// a linked worktree the sweep may remove.
fn start_sweep(system: &mut impl System) -> Result<(), Failure> {
    let repository = system.current_dir()?;
    crate::sweep::start_unattended(system, &repository)
}

// install / uninstall ---------------------------------------------------------

fn read_existing(system: &impl System, path: &Path) -> Result<Existing, Failure> {
    match system.metadata(path)? {
        None => Ok(Existing::Missing),
        Some(meta) if meta.kind == FileKind::File => Ok(Existing::File {
            bytes: system.read_file(path)?.unwrap_or_default(),
            executable: meta.executable,
        }),
        Some(_) => Ok(Existing::Other),
    }
}

fn repository_common_and_config(
    system: &impl System,
    repository: &RepositoryArg,
    default_branch: Option<&str>,
) -> Result<(PathBuf, read::HookConfig), Failure> {
    let source = match &repository.repository {
        Some(checkout) => Source::Repository(checkout),
        None => Source::Here,
    };
    let target = targets(system, source, default_branch)?
        .into_iter()
        .next()
        .ok_or_else(|| Failure::unreadable("no repository target"))?;
    let common_dir = read::located(system, &target)?.common_dir;
    let named: Vec<(DefaultSource, String)> = target.default_branches;
    let config = read::hook_config(&common_dir, &named)?;
    Ok((common_dir, config))
}

fn emit_report(
    system: &mut impl System,
    format: Format,
    report: &Report,
) -> Result<Status, Failure> {
    report
        .hooks
        .iter()
        .filter(|entry| matches!(entry.outcome, HookOutcome::Refused | HookOutcome::Failed))
        .for_each(|entry| system.warn(&format!("{}: {}", entry.hook, entry.detail)));
    if report.gc_root.outcome == HookOutcome::Failed {
        system.warn(&format!("gc-root: {}", report.gc_root.detail));
    }
    let failed = report
        .hooks
        .iter()
        .any(|entry| matches!(entry.outcome, HookOutcome::Refused | HookOutcome::Failed))
        || report.gc_root.outcome == HookOutcome::Failed;
    match format {
        Format::Text => system.print(&render(report))?,
        Format::Json => print_json(system, report)?,
    }
    Ok(if failed { Status::Failed } else { Status::Done })
}

/// Installs the three git hook shims and registers the indirect Nix GC root
/// idempotently for the repository whose common git directory is `common_dir`.
pub fn install_for_common_dir(
    system: &mut impl System,
    common_dir: &Path,
    config: &read::HookConfig,
    dry_run: bool,
) -> Result<Report, Failure> {
    let hooks_dir = install::resolve_hooks_dir(
        common_dir,
        config.hooks_path.as_deref(),
        system.environment().home().as_deref(),
    )
    .map_err(Failure::unreadable)?;
    let state_dir = names::state_dir(system.environment(), common_dir)
        .ok_or_else(|| Failure::unreadable("HOME is unset, so the state folder has no place"))?;
    let log = state_dir.join(EVENTS_FILE);
    let program = system.executable()?;
    let default_ref = config.default_ref.as_deref().unwrap_or("");

    let hooks = HookKind::ALL
        .iter()
        .map(|&kind| -> Result<HookReport, Failure> {
            let path = hooks_dir.join(kind.as_str());
            let desired = hook::shim_for(kind, &program, &log, default_ref);
            let existing = read_existing(system, &path)?;
            let (outcome, detail) = match install::plan_install(&path, &desired, &existing) {
                InstallAction::Install if dry_run => (
                    HookOutcome::Planned,
                    format!("would write {}", path.display()),
                ),
                InstallAction::Install => {
                    match system.write_executable(&path, desired.as_bytes()) {
                        Ok(()) => (HookOutcome::Installed, format!("wrote {}", path.display())),
                        Err(failure) => (HookOutcome::Failed, failure.detail),
                    }
                }
                InstallAction::Update if dry_run => (
                    HookOutcome::Planned,
                    format!("would update {}", path.display()),
                ),
                InstallAction::Update => match system.write_executable(&path, desired.as_bytes()) {
                    Ok(()) => (HookOutcome::Updated, format!("updated {}", path.display())),
                    Err(failure) => (HookOutcome::Failed, failure.detail),
                },
                InstallAction::Unchanged => (
                    HookOutcome::Unchanged,
                    format!("{} already matches", path.display()),
                ),
                InstallAction::Refuse(detail) => (HookOutcome::Refused, detail),
            };
            Ok(HookReport {
                hook: kind,
                path,
                outcome,
                detail,
            })
        })
        .collect::<Result<Vec<_>, Failure>>()?;

    let gc_root_path = install::gc_root_path(common_dir);
    let existing_link = system.read_link(&gc_root_path)?;
    let has_nix_store = build_root::on_path(system, "nix-store");
    let (gc_outcome, gc_detail) =
        match install::plan_gc_root(&program, has_nix_store, existing_link.as_deref()) {
            GcRootAction::Register(store_path) if dry_run => (
                HookOutcome::Planned,
                format!("would register {}", store_path.display()),
            ),
            GcRootAction::Register(store_path) => {
                match register_gc_root(system, common_dir, &gc_root_path, &store_path) {
                    Ok(()) => (
                        HookOutcome::Installed,
                        format!("registered {}", store_path.display()),
                    ),
                    Err(detail) => (HookOutcome::Failed, detail),
                }
            }
            GcRootAction::Unchanged => (
                HookOutcome::Unchanged,
                format!("{} already registered", gc_root_path.display()),
            ),
            GcRootAction::Skip(detail) => (HookOutcome::Skipped, detail),
        };

    Ok(Report {
        schema: SCHEMA,
        command: CommandName::HookInstall,
        dry_run,
        hooks_dir,
        hooks,
        gc_root: GcRootReport {
            path: gc_root_path,
            outcome: gc_outcome,
            detail: gc_detail,
        },
    })
}

fn run_install(args: &InstallArgs, system: &mut impl System) -> Result<Status, Failure> {
    let (common_dir, config) = repository_common_and_config(
        system,
        &args.repository,
        args.default_branch.default_branch.as_deref(),
    )?;
    let report = install_for_common_dir(system, &common_dir, &config, args.dry_run.dry_run)?;
    emit_report(system, args.format.effective_format(), &report)
}

fn register_gc_root(
    system: &mut impl System,
    common_dir: &Path,
    gc_root_path: &Path,
    store_path: &Path,
) -> Result<(), String> {
    if let Some(parent) = gc_root_path.parent() {
        system
            .create_dir(parent)
            .map_err(|failure| failure.detail)?;
    }
    let done = system
        .run(
            common_dir,
            OsStr::new("nix-store"),
            &system::args([
                OsStr::new("--add-root"),
                gc_root_path.as_os_str(),
                OsStr::new("--indirect"),
                OsStr::new("--realise"),
                store_path.as_os_str(),
            ]),
        )
        .map_err(|failure| failure.detail)?;
    if done.success() {
        Ok(())
    } else {
        Err(format!(
            "nix-store --add-root exited {}: {}",
            done.code,
            done.stderr.trim()
        ))
    }
}

fn run_uninstall(args: &UninstallArgs, system: &mut impl System) -> Result<Status, Failure> {
    let (common_dir, config) = repository_common_and_config(system, &args.repository, None)?;
    let hooks_dir = install::resolve_hooks_dir(
        &common_dir,
        config.hooks_path.as_deref(),
        system.environment().home().as_deref(),
    )
    .map_err(Failure::unreadable)?;
    let dry_run = args.dry_run.dry_run;

    let hooks = HookKind::ALL
        .iter()
        .map(|&kind| -> Result<HookReport, Failure> {
            let path = hooks_dir.join(kind.as_str());
            let existing = read_existing(system, &path)?;
            let (outcome, detail) = match install::plan_uninstall(&existing) {
                UninstallAction::Remove if dry_run => (
                    HookOutcome::Planned,
                    format!("would remove {}", path.display()),
                ),
                UninstallAction::Remove => match system.remove(&path, &hooks_dir) {
                    Ok(_) => (HookOutcome::Removed, format!("removed {}", path.display())),
                    Err(failure) => (HookOutcome::Failed, failure.detail),
                },
                UninstallAction::Unchanged => (
                    HookOutcome::Unchanged,
                    format!("{} is not installed", path.display()),
                ),
                UninstallAction::SkipForeign => (
                    HookOutcome::Skipped,
                    format!("{} is not a {PROGRAM} hook", path.display()),
                ),
            };
            Ok(HookReport {
                hook: kind,
                path,
                outcome,
                detail,
            })
        })
        .collect::<Result<Vec<_>, Failure>>()?;

    let gc_root_path = install::gc_root_path(&common_dir);
    let (gc_outcome, gc_detail) = match system.metadata(&gc_root_path)? {
        Some(_) if dry_run => (
            HookOutcome::Planned,
            format!("would remove {}", gc_root_path.display()),
        ),
        Some(_) => match system.remove(&gc_root_path, &common_dir) {
            Ok(_) => (
                HookOutcome::Removed,
                format!("removed {}", gc_root_path.display()),
            ),
            Err(failure) => (HookOutcome::Failed, failure.detail),
        },
        None => (
            HookOutcome::Unchanged,
            format!("{} is not registered", gc_root_path.display()),
        ),
    };

    let report = Report {
        schema: SCHEMA,
        command: CommandName::HookUninstall,
        dry_run,
        hooks_dir,
        hooks,
        gc_root: GcRootReport {
            path: gc_root_path,
            outcome: gc_outcome,
            detail: gc_detail,
        },
    };
    emit_report(system, args.format.effective_format(), &report)
}
