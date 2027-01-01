//! Integration tests for layered YAML configuration, `config {show, check,
//! print-default}`, legacy `config.toml` deprecation fallback, and `--json`.

mod sandbox;

use std::fs;

use git_worktree_manager::config::DEFAULTS_YAML;
use sandbox::{Sandbox, join};
use serde_json::Value;

const USER_SPARSE_YAML: &str = include_str!("fixtures/config/user-sparse.yaml");
const USER_UNKNOWN_KEY_YAML: &str = include_str!("fixtures/config/user-unknown-key.yaml");
const LEGACY_FULL_TOML: &str = include_str!("fixtures/config/legacy-full.toml");
const LEGACY_UNKNOWN_KEY_TOML: &str = include_str!("fixtures/config/legacy-unknown-key.toml");

#[test]
fn test_config_print_default_matches_shipped_yaml_verbatim() {
    let sb = Sandbox::new();
    let ran = sb.run(&["config", "print-default"], None, &[]);
    assert_eq!((ran.code, ran.stderr.as_str()), (0, ""));
    assert_eq!(ran.stdout, DEFAULTS_YAML);
}

#[test]
fn test_config_show_and_check_layer_yaml_env_and_cli_sets() {
    let sb = Sandbox::new();
    let config_dir = join(&sb.var("XDG_CONFIG_HOME"), "git-worktree-manager");
    fs::create_dir_all(&config_dir).expect("config dir");
    let config_path = join(&config_dir, "config.yaml");
    fs::write(&config_path, USER_SPARSE_YAML).expect("write config.yaml");

    let env = [
        ("GIT_WORKTREE_MANAGER__WORKSPACES_ROOT", "~/double-ws"),
        ("GIT_WORKTREE_MANAGER_VIEWS_SYMLINK", "~/legacy-views"),
    ];

    let check = sb.run(&["config", "check"], None, &env);
    assert_eq!((check.code, check.stderr.as_str()), (0, ""));
    assert_eq!(check.stdout, "config ok\n");

    let show_text = sb.run(
        &["config", "show", "--set", "ssh-aliases.cb=codeberg.org"],
        None,
        &env,
    );
    assert_eq!((show_text.code, show_text.stderr.as_str()), (0, ""));
    assert!(show_text.stdout.contains(&format!(
        "repos-root: ~/sparse-repos  # user: {config_path}"
    )));
    assert!(
        show_text
            .stdout
            .contains("workspaces-root: ~/double-ws  # env: GIT_WORKTREE_MANAGER__WORKSPACES_ROOT")
    );
    assert!(
        show_text
            .stdout
            .contains("views-symlink: ~/legacy-views  # env: GIT_WORKTREE_MANAGER_VIEWS_SYMLINK")
    );
    assert!(show_text.stdout.contains("cb: codeberg.org  # cli: --set"));

    let show_json = sb.run(
        &[
            "config",
            "show",
            "--set",
            "ssh-aliases.cb=codeberg.org",
            "--json",
        ],
        None,
        &env,
    );
    assert_eq!((show_json.code, show_json.stderr.as_str()), (0, ""));
    let parsed: Value = serde_json::from_str(&show_json.stdout).expect("json");
    let home = sb.var("HOME");
    assert_eq!(parsed["schema"], 1);
    assert_eq!(parsed["command"], "config show");
    assert_eq!(parsed["source"], config_path);
    assert_eq!(parsed["deprecated_toml"], false);
    assert_eq!(parsed["config"]["repos_root"], join(&home, "sparse-repos"));
    assert_eq!(
        parsed["config"]["workspaces_root"],
        join(&home, "double-ws")
    );
    assert_eq!(
        parsed["config"]["views_symlink"],
        join(&home, "legacy-views")
    );
    assert_eq!(parsed["config"]["ssh_aliases"]["gh-work"], "github.com");
    assert_eq!(parsed["config"]["ssh_aliases"]["cb"], "codeberg.org");
    assert_eq!(parsed["provenance"]["ssh-aliases.cb"], "cli: --set");
}

#[test]
fn test_legacy_config_toml_loads_read_only_with_deprecation_warning() {
    let sb = Sandbox::new();
    let config_dir = join(&sb.var("XDG_CONFIG_HOME"), "git-worktree-manager");
    fs::create_dir_all(&config_dir).expect("config dir");
    let toml_path = join(&config_dir, "config.toml");
    fs::write(&toml_path, LEGACY_FULL_TOML).expect("write config.toml");

    let show = sb.run(&["config", "show"], None, &[]);
    assert_eq!(show.code, 0, "stderr: {}", show.stderr);
    assert!(
        show.stderr.contains("deprecated TOML config"),
        "stderr: {}",
        show.stderr
    );
    assert!(
        show.stderr.contains("config.yaml"),
        "stderr: {}",
        show.stderr
    );
    assert!(show.stdout.contains(&format!(
        "repos-root: ~/file-repos  # user (deprecated TOML): {toml_path}"
    )));
    assert!(!show.stdout.contains("repos_root"));

    let check = sb.run(&["config", "check", "--json"], None, &[]);
    assert_eq!(check.code, 0, "stderr: {}", check.stderr);
    assert!(check.stderr.contains("deprecated TOML config"));
    let parsed: Value = serde_json::from_str(&check.stdout).expect("json");
    assert_eq!(parsed["ok"], true);
    assert_eq!(parsed["deprecated_toml"], true);
    assert_eq!(parsed["source"], toml_path);
}

#[test]
fn test_config_check_fails_on_invalid_or_missing_files() {
    let sb = Sandbox::new();
    let bad_yaml = join(&sb.tmp, "bad.yaml");
    let bad_toml = join(&sb.tmp, "bad.toml");
    fs::write(&bad_yaml, USER_UNKNOWN_KEY_YAML).expect("write bad.yaml");
    fs::write(&bad_toml, LEGACY_UNKNOWN_KEY_TOML).expect("write bad.toml");

    let ran_yaml = sb.run(
        &["config", "check", "--config", &bad_yaml, "--json"],
        None,
        &[],
    );
    assert_eq!(ran_yaml.code, 1);
    assert!(!ran_yaml.stderr.is_empty());
    let err_json: Value = serde_json::from_str(&ran_yaml.stdout).expect("error json");
    assert_eq!(err_json["command"], "config check");
    assert_eq!(err_json["error"]["code"], "unreadable");

    let ran_toml = sb.run(&["config", "check", "--config", &bad_toml], None, &[]);
    assert_eq!(ran_toml.code, 1);
    assert!(!ran_toml.stderr.is_empty());

    let missing = join(&sb.tmp, "does-not-exist.yaml");
    let ran_missing = sb.run(&["config", "check", "--config", &missing], None, &[]);
    assert_eq!(ran_missing.code, 1);
    assert!(ran_missing.stderr.contains("does-not-exist.yaml"));
}

#[test]
fn test_json_shorthand_matches_format_json_and_conflicts_with_format() {
    let sb = Sandbox::new();
    let via_format = sb.run(&["rules", "--format", "json"], None, &[]);
    let via_shorthand = sb.run(&["rules", "--json"], None, &[]);
    assert_eq!((via_format.code, via_format.stderr.as_str()), (0, ""));
    assert_eq!((via_shorthand.code, via_shorthand.stderr.as_str()), (0, ""));
    assert_eq!(via_shorthand.stdout, via_format.stdout);

    let conflict = sb.run(&["rules", "--json", "--format", "text"], None, &[]);
    assert_eq!((conflict.code, conflict.stdout.as_str()), (2, ""));
    assert!(!conflict.stderr.is_empty());
}
