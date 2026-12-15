//! Layout-agnostic user configuration loaded with strict precedence:
//! `CLI flags > environment variables > optional config.toml`.
//!
//! Supported environment variables:
//! - `GIT_WORKTREE_MANAGER_CONFIG`: override path to `config.toml`
//! - `GIT_WORKTREE_MANAGER_REPOS_ROOT`: canonical repositories root
//! - `GIT_WORKTREE_MANAGER_WORKSPACES_ROOT`: linked workspaces root
//! - `GIT_WORKTREE_MANAGER_VIEWS_SYMLINK`: views symlink path
//!
//! Default config file path: `${XDG_CONFIG_HOME:-~/.config}/git-worktree-manager/config.toml`.
//!
//! Supported `config.toml` schema:
//! ```toml
//! repos_root = "~/path/to/repos"
//! workspaces_root = "~/path/to/workspaces"
//! views_symlink = "~/path/to/views"
//!
//! [ssh_aliases]
//! gh-work = "github.com"
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::environment::Environment;
use crate::names;
use crate::system::{Failure, System};

pub const ENV_CONFIG: &str = "GIT_WORKTREE_MANAGER_CONFIG";
pub const ENV_REPOS_ROOT: &str = "GIT_WORKTREE_MANAGER_REPOS_ROOT";
pub const ENV_WORKSPACES_ROOT: &str = "GIT_WORKTREE_MANAGER_WORKSPACES_ROOT";
pub const ENV_VIEWS_SYMLINK: &str = "GIT_WORKTREE_MANAGER_VIEWS_SYMLINK";

/// Resolved layout configuration after layering CLI flags, environment
/// variables, and optional `config.toml`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LayoutConfig {
    pub repos_root: Option<PathBuf>,
    pub workspaces_root: Option<PathBuf>,
    pub views_symlink: Option<PathBuf>,
    pub ssh_aliases: BTreeMap<String, String>,
}

/// Optional CLI overrides applied at highest precedence over env vars and
/// `config.toml`.
#[derive(Clone, Debug, Default)]
pub struct LayoutOverrides<'a> {
    pub repos_root: Option<&'a Path>,
    pub workspaces_root: Option<&'a Path>,
    pub views_symlink: Option<&'a Path>,
    pub ssh_aliases: Option<&'a BTreeMap<String, String>>,
}

impl LayoutConfig {
    /// Loads configuration with precedence `CLI overrides > env vars > config.toml`.
    pub fn load(system: &impl System, overrides: &LayoutOverrides<'_>) -> Result<Self, Failure> {
        let env = system.environment();
        let mut cfg = Self::load_file(system)?;

        if let Some(val) = non_empty_env(env, ENV_REPOS_ROOT) {
            cfg.repos_root = Some(expand_tilde(&val, env));
        }
        if let Some(val) = non_empty_env(env, ENV_WORKSPACES_ROOT) {
            cfg.workspaces_root = Some(expand_tilde(&val, env));
        }
        if let Some(val) = non_empty_env(env, ENV_VIEWS_SYMLINK) {
            cfg.views_symlink = Some(expand_tilde(&val, env));
        }

        if let Some(path) = overrides.repos_root {
            cfg.repos_root = Some(expand_tilde_path(path, env));
        }
        if let Some(path) = overrides.workspaces_root {
            cfg.workspaces_root = Some(expand_tilde_path(path, env));
        }
        if let Some(path) = overrides.views_symlink {
            cfg.views_symlink = Some(expand_tilde_path(path, env));
        }
        if let Some(aliases) = overrides.ssh_aliases {
            for (alias, forge) in aliases {
                cfg.ssh_aliases
                    .insert(alias.to_ascii_lowercase(), forge.to_ascii_lowercase());
            }
        }

        Ok(cfg)
    }

    fn load_file(system: &impl System) -> Result<Self, Failure> {
        let env = system.environment();
        let (path, explicit) = match non_empty_env(env, ENV_CONFIG) {
            Some(raw) => (Some(expand_tilde(&raw, env)), true),
            None => (names::config_file(env), false),
        };
        let Some(path) = path else {
            return Ok(Self::default());
        };
        let Some(bytes) = system.read_file(&path)? else {
            if explicit {
                return Err(Failure::unreadable(format!(
                    "{}: config file named by {ENV_CONFIG} not found",
                    path.display()
                )));
            }
            return Ok(Self::default());
        };
        let text = std::str::from_utf8(&bytes).map_err(|error| {
            Failure::unreadable(format!("{}: invalid UTF-8: {error}", path.display()))
        })?;
        parse_toml(text, &path, env)
    }
}

fn non_empty_env(env: &Environment, key: &str) -> Option<String> {
    env.var(key)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn expand_tilde(raw: &str, env: &Environment) -> PathBuf {
    if raw == "~"
        && let Some(home) = env.home()
    {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = env.home()
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn expand_tilde_path(path: &Path, env: &Environment) -> PathBuf {
    match path.to_str() {
        Some(text) => expand_tilde(text, env),
        None => path.to_path_buf(),
    }
}

/// Pure parser for the flat `config.toml` schema.
pub fn parse_toml(text: &str, source: &Path, env: &Environment) -> Result<LayoutConfig, Failure> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Section {
        Root,
        SshAliases,
    }

    let mut cfg = LayoutConfig::default();
    let mut section = Section::Root;

    for (idx, raw_line) in text.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let header = line[1..line.len() - 1].trim();
            section = match header {
                "ssh_aliases" => Section::SshAliases,
                other => {
                    return Err(Failure::unreadable(format!(
                        "{}:{line_no}: unknown config section [{other}]",
                        source.display()
                    )));
                }
            };
            continue;
        }

        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err(Failure::unreadable(format!(
                "{}:{line_no}: expected `key = \"value\"`",
                source.display()
            )));
        };
        let key = parse_key(raw_key.trim(), source, line_no)?;
        let val = parse_string(raw_val.trim(), source, line_no)?;

        match section {
            Section::Root => match key.as_str() {
                "repos_root" => {
                    if !val.is_empty() {
                        cfg.repos_root = Some(expand_tilde(&val, env));
                    }
                }
                "workspaces_root" => {
                    if !val.is_empty() {
                        cfg.workspaces_root = Some(expand_tilde(&val, env));
                    }
                }
                "views_symlink" => {
                    if !val.is_empty() {
                        cfg.views_symlink = Some(expand_tilde(&val, env));
                    }
                }
                other => {
                    return Err(Failure::unreadable(format!(
                        "{}:{line_no}: unknown config key `{other}`",
                        source.display()
                    )));
                }
            },
            Section::SshAliases => {
                let alias = key.trim().to_ascii_lowercase();
                let forge = val.trim().to_ascii_lowercase();
                if alias.is_empty() || forge.is_empty() {
                    return Err(Failure::unreadable(format!(
                        "{}:{line_no}: ssh_aliases entries must have non-empty alias and forge",
                        source.display()
                    )));
                }
                cfg.ssh_aliases.insert(alias, forge);
            }
        }
    }

    Ok(cfg)
}

fn strip_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_double => escaped = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '#' if !in_double && !in_single => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn parse_key(raw: &str, source: &Path, line_no: usize) -> Result<String, Failure> {
    if raw.starts_with('"') || raw.starts_with('\'') {
        return parse_string(raw, source, line_no);
    }
    if raw.is_empty()
        || !raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        return Err(Failure::unreadable(format!(
            "{}:{line_no}: invalid key `{raw}`",
            source.display()
        )));
    }
    Ok(raw.to_owned())
}

fn parse_string(raw: &str, source: &Path, line_no: usize) -> Result<String, Failure> {
    if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
        return Ok(inner.to_owned());
    }
    if let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(other) => {
                        return Err(Failure::unreadable(format!(
                            "{}:{line_no}: unsupported escape `\\{other}`",
                            source.display()
                        )));
                    }
                    None => {
                        return Err(Failure::unreadable(format!(
                            "{}:{line_no}: trailing backslash in string",
                            source.display()
                        )));
                    }
                }
            } else {
                out.push(ch);
            }
        }
        return Ok(out);
    }
    Err(Failure::unreadable(format!(
        "{}:{line_no}: expected quoted string value, got `{raw}`",
        source.display()
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::Fake;

    fn fake_env(pairs: &[(&str, &str)]) -> Fake {
        let env = Environment::from_pairs(pairs.iter().copied());
        Fake::new("2026-12-15T12:00:00Z".parse().expect("time")).with_environment(env)
    }

    #[test]
    fn test_missing_default_config_returns_empty_neutral_config() {
        let system = fake_env(&[("HOME", "/home/tester")]);
        let cfg = LayoutConfig::load(&system, &LayoutOverrides::default()).expect("load");
        assert_eq!(cfg, LayoutConfig::default());
    }

    #[test]
    fn test_layering_cli_over_env_over_config_toml() {
        let system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
            (ENV_WORKSPACES_ROOT, "~/env-workspaces"),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.toml",
            br#"
# User layout configuration
repos_root = "~/file-repos"
workspaces_root = "~/file-workspaces"
views_symlink = "~/file-views"

[ssh_aliases]
gh-work = "github.com"
"git-custom" = "git.example.com"
"#,
        );

        let mut cli_aliases = BTreeMap::new();
        cli_aliases.insert("gh-work".to_owned(), "enterprise.example.com".to_owned());
        cli_aliases.insert("cb".to_owned(), "codeberg.org".to_owned());

        let cli_repos = PathBuf::from("/cli/repos");
        let cfg = LayoutConfig::load(
            &system,
            &LayoutOverrides {
                repos_root: Some(&cli_repos),
                workspaces_root: None,
                views_symlink: None,
                ssh_aliases: Some(&cli_aliases),
            },
        )
        .expect("load");

        assert_eq!(cfg.repos_root, Some(PathBuf::from("/cli/repos")));
        assert_eq!(
            cfg.workspaces_root,
            Some(PathBuf::from("/home/tester/env-workspaces"))
        );
        assert_eq!(
            cfg.views_symlink,
            Some(PathBuf::from("/home/tester/file-views"))
        );
        assert_eq!(
            cfg.ssh_aliases.get("gh-work").map(String::as_str),
            Some("enterprise.example.com")
        );
        assert_eq!(
            cfg.ssh_aliases.get("git-custom").map(String::as_str),
            Some("git.example.com")
        );
        assert_eq!(
            cfg.ssh_aliases.get("cb").map(String::as_str),
            Some("codeberg.org")
        );
    }

    #[test]
    fn test_explicit_env_config_path_errors_when_missing() {
        let system = fake_env(&[
            ("HOME", "/home/tester"),
            (ENV_CONFIG, "/home/tester/missing.toml"),
        ]);
        let err = LayoutConfig::load(&system, &LayoutOverrides::default()).unwrap_err();
        assert!(err.detail.contains("missing.toml"));
    }
}
