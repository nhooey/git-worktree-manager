//! `config`: inspect effective layered YAML configuration, validate config
//! layers, and print the shipped defaults file verbatim.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::Serialize;

use crate::cli::{Format, FormatArg};
use crate::commands::{Status, print_json};
use crate::config::{
    ConfigSource, DEFAULTS_YAML, LayoutConfig, LayoutOverrides, LoadOptions, LoadedLayout,
};
use crate::model::ids::CommandName;
use crate::model::report::SCHEMA;
use crate::system::{Failure, System};

#[derive(clap::Subcommand, Clone, Debug, PartialEq, Eq)]
#[command(subcommand_value_name = "action")]
pub enum Command {
    /// Print the effective merged configuration with per-key provenance
    Show(InspectArgs),
    /// Validate the effective configuration and exit 0 on success or 1 on error
    Check(InspectArgs),
    /// Print the shipped default YAML configuration verbatim with comments
    PrintDefault,
}

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct InspectArgs {
    /// Explicit configuration file path instead of XDG discovery
    #[arg(long, value_name = "file")]
    pub config: Option<PathBuf>,
    /// Override a configuration key as `key.path=yaml_value` (repeatable)
    #[arg(long = "set", value_name = "key=value")]
    pub sets: Vec<String>,
    #[command(flatten)]
    pub format: FormatArg,
}

/// What `config show --format json` prints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ShowReport {
    pub schema: u32,
    pub command: CommandName,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<PathBuf>,
    pub deprecated_toml: bool,
    pub config: LayoutConfig,
    pub provenance: BTreeMap<String, String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// What `config check --format json` prints.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CheckReport {
    pub schema: u32,
    pub command: CommandName,
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<PathBuf>,
    pub deprecated_toml: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
}

/// Dispatches `config show`, `config check`, or `config print-default`.
///
/// # Errors
/// Returns [`Failure`] when loading, validating, rendering, or printing fails.
pub fn run(command: &Command, system: &mut impl System) -> Result<Status, Failure> {
    match command {
        Command::Show(args) => run_show(args, system),
        Command::Check(args) => run_check(args, system),
        Command::PrintDefault => {
            system.print(DEFAULTS_YAML)?;
            Ok(Status::Done)
        }
    }
}

fn load_for_inspect(args: &InspectArgs, system: &mut impl System) -> Result<LoadedLayout, Failure> {
    let loaded = LayoutConfig::load_loaded(
        system,
        &LoadOptions {
            explicit_config: args.config.as_deref(),
            cli_sets: &args.sets,
            overrides: LayoutOverrides::default(),
        },
    )?;
    for warning in &loaded.warnings {
        system.warn(warning);
    }
    Ok(loaded)
}

fn split_source(source: Option<ConfigSource>) -> (Option<PathBuf>, bool) {
    match source {
        Some(ConfigSource::Yaml(path)) => (Some(path), false),
        Some(ConfigSource::DeprecatedToml(path)) => (Some(path), true),
        None => (None, false),
    }
}

fn run_show(args: &InspectArgs, system: &mut impl System) -> Result<Status, Failure> {
    let loaded = load_for_inspect(args, system)?;

    match args.format.effective_format() {
        Format::Text => {
            let yaml = loaded.render_annotated_yaml()?;
            system.print(&yaml)?;
        }
        Format::Json => {
            let provenance = loaded.provenance_map();
            let (source, deprecated_toml) = split_source(loaded.source);
            let report = ShowReport {
                schema: SCHEMA,
                command: CommandName::ConfigShow,
                source,
                deprecated_toml,
                config: loaded.config,
                provenance,
                warnings: loaded.warnings,
            };
            print_json(system, &report)?;
        }
    }

    Ok(Status::Done)
}

fn run_check(args: &InspectArgs, system: &mut impl System) -> Result<Status, Failure> {
    let loaded = load_for_inspect(args, system)?;

    match args.format.effective_format() {
        Format::Text => system.print("config ok\n")?,
        Format::Json => {
            let (source, deprecated_toml) = split_source(loaded.source);
            let report = CheckReport {
                schema: SCHEMA,
                command: CommandName::ConfigCheck,
                ok: true,
                source,
                deprecated_toml,
                warnings: loaded.warnings,
            };
            print_json(system, &report)?;
        }
    }

    Ok(Status::Done)
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use crate::cli;
    use crate::commands::Status;
    use crate::config::DEFAULTS_YAML;
    use crate::environment::Environment;
    use crate::names::PROGRAM;
    use crate::system::Fake;

    const USER_SPARSE_YAML: &str = include_str!("../../tests/fixtures/config/user-sparse.yaml");
    const USER_UNKNOWN_KEY_YAML: &str =
        include_str!("../../tests/fixtures/config/user-unknown-key.yaml");
    const LEGACY_SPARSE_TOML: &str = include_str!("../../tests/fixtures/config/legacy-sparse.toml");

    fn argv(words: &[&str]) -> Vec<OsString> {
        std::iter::once(PROGRAM)
            .chain(words.iter().copied())
            .map(OsString::from)
            .collect()
    }

    fn fake_env(pairs: &[(&str, &str)]) -> Fake {
        let env = Environment::from_pairs(pairs.iter().copied());
        Fake::new("2026-12-15T12:00:00Z".parse().expect("time")).with_environment(env)
    }

    #[test]
    fn test_config_print_default_outputs_shipped_yaml_verbatim() {
        let mut system = fake_env(&[("HOME", "/home/tester")]);
        assert_eq!(
            cli::run(argv(&["config", "print-default"]), &mut system),
            Status::Done
        );
        assert_eq!(system.stdout, DEFAULTS_YAML);
        assert_eq!(system.stderr, "");
    }

    #[test]
    fn test_config_show_text_and_json_include_provenance() {
        let mut text_system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
            ("GIT_WORKTREE_MANAGER__WORKSPACES_ROOT", "~/ws"),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.yaml",
            USER_SPARSE_YAML,
        );

        assert_eq!(
            cli::run(
                argv(&["config", "show", "--set", "views-symlink=~/views"]),
                &mut text_system
            ),
            Status::Done
        );
        assert!(text_system.stdout.contains(
            "repos-root: ~/sparse-repos  # user: /home/tester/.config/git-worktree-manager/config.yaml"
        ));
        assert!(
            text_system
                .stdout
                .contains("workspaces-root: ~/ws  # env: GIT_WORKTREE_MANAGER__WORKSPACES_ROOT")
        );
        assert!(
            text_system
                .stdout
                .contains("views-symlink: ~/views  # cli: --set")
        );
        assert_eq!(text_system.stderr, "");

        let mut json_system = text_system.clone();
        json_system.stdout.clear();
        json_system.stderr.clear();
        assert_eq!(
            cli::run(
                argv(&["config", "show", "--set", "views-symlink=~/views", "--json"]),
                &mut json_system
            ),
            Status::Done
        );
        let parsed: serde_json::Value = serde_json::from_str(&json_system.stdout).expect("json");
        assert_eq!(parsed["schema"], 1);
        assert_eq!(parsed["command"], "config show");
        assert_eq!(parsed["deprecated_toml"], false);
        assert_eq!(parsed["config"]["repos_root"], "/home/tester/sparse-repos");
        assert_eq!(parsed["config"]["workspaces_root"], "/home/tester/ws");
        assert_eq!(parsed["config"]["views_symlink"], "/home/tester/views");
        assert_eq!(parsed["provenance"]["views-symlink"], "cli: --set");
        assert_eq!(
            parsed["provenance"]["workspaces-root"],
            "env: GIT_WORKTREE_MANAGER__WORKSPACES_ROOT"
        );
    }

    #[test]
    fn test_config_check_reports_ok_warns_on_legacy_toml_and_fails_on_invalid() {
        let mut ok_system = fake_env(&[("HOME", "/home/tester")]).with_file(
            "/home/tester/.config/git-worktree-manager/config.toml",
            LEGACY_SPARSE_TOML,
        );
        assert_eq!(
            cli::run(argv(&["config", "check"]), &mut ok_system),
            Status::Done
        );
        assert_eq!(ok_system.stdout, "config ok\n");
        assert!(ok_system.stderr.contains("deprecated TOML config"));

        let mut json_ok = fake_env(&[("HOME", "/home/tester")]).with_file(
            "/home/tester/.config/git-worktree-manager/config.yaml",
            USER_SPARSE_YAML,
        );
        assert_eq!(
            cli::run(argv(&["config", "check", "--json"]), &mut json_ok),
            Status::Done
        );
        let parsed: serde_json::Value = serde_json::from_str(&json_ok.stdout).expect("json");
        assert_eq!(parsed["ok"], true);
        assert_eq!(parsed["command"], "config check");
        assert_eq!(parsed["deprecated_toml"], false);

        let mut bad_system = fake_env(&[("HOME", "/home/tester")])
            .with_file("/home/tester/bad.yaml", USER_UNKNOWN_KEY_YAML);
        assert_eq!(
            cli::run(
                argv(&[
                    "config",
                    "check",
                    "--config",
                    "/home/tester/bad.yaml",
                    "--json"
                ]),
                &mut bad_system
            ),
            Status::Failed
        );
        assert!(!bad_system.stderr.is_empty());
        let err_json: serde_json::Value = serde_json::from_str(&bad_system.stdout).expect("json");
        assert_eq!(err_json["command"], "config check");
        assert_eq!(err_json["error"]["code"], "unreadable");
    }
}
