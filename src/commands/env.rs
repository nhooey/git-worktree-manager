//! `env`: shell exports for the build root, plus idempotent repository setup
//! (git hooks, local git config, and a rate-limited detached backstop sweep).
//! Exits 0 and emits nothing outside a git worktree so global `direnvrc`
//! hooks can run `eval "$(git-worktree-manager env)"` unconditionally.

use std::ffi::OsStr;
use std::path::Path;

use serde::Serialize;

use crate::build_root::{self, Export, Language, Platform};
use crate::cli::{Format, FormatArg, RepositoryArg};
use crate::commands::hook::{self, HookOutcome};
use crate::commands::{Status, print_json};
use crate::model::ids::{CommandName, ErrorCode};
use crate::model::report::SCHEMA;
use crate::model::settings::Unattended;
use crate::names::{PROGRAM, SettingKey};
use crate::read;
use crate::sweep::backstop;
use crate::system::{self, Failure, System};

pub use crate::build_root::Shell;

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
#[command(after_help = format!("Example: eval \"$({PROGRAM} env --languages rust,python)\""))]
pub struct Args {
    /// Comma- or space-separated languages, by name or alias (default:
    /// detected from the files at the worktree's root)
    #[arg(long, value_name = "list")]
    pub languages: Option<String>,
    /// The syntax of the lines
    #[arg(long, value_enum, value_name = "shell", default_value_t)]
    pub shell: Shell,
    #[command(flatten)]
    pub repository: RepositoryArg,
    #[command(flatten)]
    pub format: FormatArg,
}

/// What `env --format json` prints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub schema: u32,
    pub command: CommandName,
    pub worktree: String,
    pub languages: Vec<Language>,
    pub exports: Vec<Export>,
}

/// Pure decision: which repository-local git config keys need to be written,
/// given the current local values of `remote.origin.prune` and
/// `worktreeManager.unattended`.
pub fn local_config_updates(
    prune: Option<&str>,
    unattended: Option<&str>,
) -> Vec<(String, String)> {
    let mut updates = Vec::new();
    if prune.map(str::trim) != Some("true") {
        updates.push(("remote.origin.prune".to_owned(), "true".to_owned()));
    }
    if unattended
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .is_none()
    {
        updates.push((
            SettingKey::Unattended.config_key(),
            Unattended::Report.as_str().to_owned(),
        ));
    }
    updates
}

/// Installs git hooks, sets repository-local git config when values differ,
/// and starts a detached backstop sweep if `last-sweep.json` is absent or
/// stale. Failures warn on stderr without blocking shell exports.
fn ensure_repo_setup(system: &mut impl System, common_dir: &Path, worktree: &Path) {
    match read::hook_config(common_dir, &[])
        .and_then(|config| hook::install_for_common_dir(system, common_dir, &config, false))
    {
        Ok(report) => {
            report
                .hooks
                .iter()
                .filter(|entry| matches!(entry.outcome, HookOutcome::Refused | HookOutcome::Failed))
                .for_each(|entry| system.warn(&format!("{}: {}", entry.hook, entry.detail)));
            if report.gc_root.outcome == HookOutcome::Failed {
                system.warn(&format!("gc-root: {}", report.gc_root.detail));
            }
        }
        Err(failure) => system.warn(&format!("installing hooks: {}", failure.detail)),
    }

    let unattended_key = SettingKey::Unattended.config_key();
    match (
        read::local_config(common_dir, "remote.origin.prune"),
        read::local_config(common_dir, &unattended_key),
    ) {
        (Ok(prune), Ok(unattended)) => {
            for (key, value) in local_config_updates(prune.as_deref(), unattended.as_deref()) {
                match system.git_act(
                    worktree,
                    &system::args([
                        OsStr::new("config"),
                        OsStr::new("--local"),
                        OsStr::new(&key),
                        OsStr::new(&value),
                    ]),
                ) {
                    Ok(done) if !done.success() => system.warn(&format!(
                        "git config --local {key} {value} exited {}: {}",
                        done.code,
                        done.stderr.trim()
                    )),
                    Err(failure) => {
                        system.warn(&format!("setting {key}: {}", failure.detail));
                    }
                    Ok(_) => {}
                }
            }
        }
        (Err(failure), _) | (_, Err(failure)) => {
            system.warn(&format!("reading local git config: {}", failure.detail));
        }
    }

    if let Err(failure) = backstop::trigger_if_stale(system, common_dir) {
        system.warn(&format!("backstop sweep: {}", failure.detail));
    }
}

pub fn run(args: &Args, system: &mut impl System) -> Result<Status, Failure> {
    let asked = args.languages.as_deref().map(build_root::parse_languages);
    if let Some((_, unknown)) = asked.as_ref().filter(|(_, unknown)| !unknown.is_empty()) {
        let known: Vec<&str> = Language::ALL.iter().map(|l| l.as_str()).collect();
        system.warn(&format!(
            "unknown languages: {}; known: {}",
            unknown.join(", "),
            known.join(", ")
        ));
        return Ok(Status::Usage);
    }
    let path = match &args.repository.repository {
        Some(path) => path.clone(),
        None => system.current_dir()?,
    };
    let place = match build_root::place(system, &path) {
        Ok(place) => place,
        Err(failure) if failure.code == ErrorCode::NotARepository => return Ok(Status::Done),
        Err(failure) => return Err(failure),
    };
    ensure_repo_setup(system, &place.common_dir, &place.layout.worktree);
    let languages = match asked {
        Some((languages, _)) => languages,
        None => build_root::detect_in_worktree(system, &place.layout.worktree)?,
    };
    let exports = build_root::exports(
        &place.layout,
        &languages,
        system.environment(),
        Platform::current(),
    );
    match args.format.effective_format() {
        Format::Text => system.print(&build_root::render(&exports, args.shell))?,
        Format::Json => print_json(
            system,
            &Report {
                schema: SCHEMA,
                command: CommandName::Env,
                worktree: place.layout.worktree.to_string_lossy().into_owned(),
                languages,
                exports,
            },
        )?,
    }
    Ok(Status::Done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_local_config_updates_sets_missing_and_preserves_existing() {
        assert_eq!(
            local_config_updates(None, None),
            vec![
                ("remote.origin.prune".to_owned(), "true".to_owned()),
                ("worktreeManager.unattended".to_owned(), "report".to_owned()),
            ]
        );
        assert_eq!(
            local_config_updates(Some("false"), Some("")),
            vec![
                ("remote.origin.prune".to_owned(), "true".to_owned()),
                ("worktreeManager.unattended".to_owned(), "report".to_owned()),
            ]
        );
        assert_eq!(
            local_config_updates(Some("true"), Some("report")),
            Vec::<(String, String)>::new()
        );
        assert_eq!(
            local_config_updates(Some("true"), Some("sweep")),
            Vec::<(String, String)>::new()
        );
    }
}
