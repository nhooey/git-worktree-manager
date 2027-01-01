//! Layout-agnostic user configuration loaded via `cli-plugin-config` over
//! shipped YAML defaults with per-key provenance and a read-only deprecated
//! `config.toml` fallback.
//!
//! Precedence (lowest to highest):
//! 1. Shipped defaults (`config/git-worktree-manager.default.yaml`)
//! 2. User config file: `--config <path>` or `GIT_WORKTREE_MANAGER_CONFIG`,
//!    otherwise `${XDG_CONFIG_HOME:-~/.config}/git-worktree-manager/config.yaml`
//!    (falling back read-only to `config.toml` with a deprecation warning)
//! 3. `GIT_WORKTREE_MANAGER__*` environment variables (`kebab-case`)
//! 4. Legacy single-underscore environment variables
//!    (`GIT_WORKTREE_MANAGER_REPOS_ROOT`, `GIT_WORKTREE_MANAGER_WORKSPACES_ROOT`,
//!    `GIT_WORKTREE_MANAGER_VIEWS_SYMLINK`)
//! 5. CLI `--set <key=value>` overrides and explicit CLI flags (`LayoutOverrides`)

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use cli_plugin_config::{EnvKeyCase, LoadSpec, Loaded, NamedYaml, expand_tilde, load_from};
use serde::{Deserialize, Serialize};

use crate::environment::Environment;
use crate::names::{self, PROGRAM};
use crate::system::{Failure, System};

/// Embedded standalone defaults YAML shipped inside the binary.
pub const DEFAULTS_YAML: &str = include_str!("../config/git-worktree-manager.default.yaml");

/// Environment variable overriding the user configuration file path.
pub const ENV_CONFIG: &str = "GIT_WORKTREE_MANAGER_CONFIG";
/// Legacy single-underscore environment variable for `repos-root`.
pub const ENV_REPOS_ROOT: &str = "GIT_WORKTREE_MANAGER_REPOS_ROOT";
/// Legacy single-underscore environment variable for `workspaces-root`.
pub const ENV_WORKSPACES_ROOT: &str = "GIT_WORKTREE_MANAGER_WORKSPACES_ROOT";
/// Legacy single-underscore environment variable for `views-symlink`.
pub const ENV_VIEWS_SYMLINK: &str = "GIT_WORKTREE_MANAGER_VIEWS_SYMLINK";

const ENV_PREFIX: &str = "GIT_WORKTREE_MANAGER__";

#[derive(Clone, Copy, Debug)]
struct LegacyEnvMapping {
    legacy_var: &'static str,
    canonical_var: &'static str,
    yaml_key: &'static str,
    canonical_label: &'static str,
    legacy_label: &'static str,
}

const LEGACY_ENV_MAPPINGS: &[LegacyEnvMapping] = &[
    LegacyEnvMapping {
        legacy_var: ENV_REPOS_ROOT,
        canonical_var: "GIT_WORKTREE_MANAGER__REPOS_ROOT",
        yaml_key: "repos-root",
        canonical_label: "env: GIT_WORKTREE_MANAGER__REPOS_ROOT",
        legacy_label: "env: GIT_WORKTREE_MANAGER_REPOS_ROOT",
    },
    LegacyEnvMapping {
        legacy_var: ENV_WORKSPACES_ROOT,
        canonical_var: "GIT_WORKTREE_MANAGER__WORKSPACES_ROOT",
        yaml_key: "workspaces-root",
        canonical_label: "env: GIT_WORKTREE_MANAGER__WORKSPACES_ROOT",
        legacy_label: "env: GIT_WORKTREE_MANAGER_WORKSPACES_ROOT",
    },
    LegacyEnvMapping {
        legacy_var: ENV_VIEWS_SYMLINK,
        canonical_var: "GIT_WORKTREE_MANAGER__VIEWS_SYMLINK",
        yaml_key: "views-symlink",
        canonical_label: "env: GIT_WORKTREE_MANAGER__VIEWS_SYMLINK",
        legacy_label: "env: GIT_WORKTREE_MANAGER_VIEWS_SYMLINK",
    },
];

/// Resolved layout configuration after layering shipped defaults, user config,
/// environment variables, and CLI overrides.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LayoutConfig {
    pub repos_root: Option<PathBuf>,
    pub workspaces_root: Option<PathBuf>,
    pub views_symlink: Option<PathBuf>,
    pub ssh_aliases: BTreeMap<String, String>,
}

/// Optional CLI overrides applied at highest precedence over config and env.
#[derive(Clone, Debug, Default)]
pub struct LayoutOverrides<'a> {
    pub repos_root: Option<&'a Path>,
    pub workspaces_root: Option<&'a Path>,
    pub views_symlink: Option<&'a Path>,
    pub ssh_aliases: Option<&'a BTreeMap<String, String>>,
}

/// Inputs for [`LayoutConfig::load_loaded`].
#[derive(Clone, Debug, Default)]
pub struct LoadOptions<'a> {
    pub explicit_config: Option<&'a Path>,
    pub cli_sets: &'a [String],
    pub overrides: LayoutOverrides<'a>,
}

/// Which user configuration file supplied the user layer, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConfigSource {
    Yaml(PathBuf),
    DeprecatedToml(PathBuf),
}

impl ConfigSource {
    /// Path to the user configuration file that supplied the user layer.
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            Self::Yaml(path) | Self::DeprecatedToml(path) => path,
        }
    }

    /// Whether the user layer came from the deprecated `config.toml` fallback.
    #[must_use]
    pub fn is_deprecated_toml(&self) -> bool {
        matches!(self, Self::DeprecatedToml(_))
    }
}

struct EffectiveEnv {
    vars: BTreeMap<String, String>,
    remaps: Vec<&'static LegacyEnvMapping>,
}

/// Deserialized layout configuration paired with provenance metadata and any
/// deprecation warnings produced while loading.
#[derive(Debug)]
pub struct LoadedLayout {
    pub config: LayoutConfig,
    pub source: Option<ConfigSource>,
    pub warnings: Vec<String>,
    loaded: Loaded<RawLayoutConfig>,
    legacy_env_remaps: Vec<&'static LegacyEnvMapping>,
}

impl LoadedLayout {
    /// Returns the provenance label for a canonical dotted YAML key path
    /// (for example `"repos-root"` or `"ssh-aliases.gh-work"`).
    #[must_use]
    pub fn provenance(&self, path: &str) -> Option<String> {
        let origin = self.loaded.provenance(path)?;
        let remapped = self
            .legacy_env_remaps
            .iter()
            .find(|remap| path == remap.yaml_key && origin == remap.canonical_label)
            .map(|remap| remap.legacy_label.to_owned());
        Some(remapped.unwrap_or(origin))
    }

    /// Returns per-key provenance for every effective leaf key in the layout config.
    #[must_use]
    pub fn provenance_map(&self) -> BTreeMap<String, String> {
        let scalar_entries = LEGACY_ENV_MAPPINGS.iter().filter_map(|mapping| {
            self.provenance(mapping.yaml_key)
                .map(|origin| (mapping.yaml_key.to_owned(), origin))
        });

        let alias_entries: Vec<(String, String)> = if self.loaded.value.ssh_aliases.is_empty() {
            self.provenance("ssh-aliases")
                .map(|origin| ("ssh-aliases".to_owned(), origin))
                .into_iter()
                .collect()
        } else {
            self.loaded
                .value
                .ssh_aliases
                .keys()
                .filter_map(|raw_alias| {
                    let raw_path = format!("ssh-aliases.{raw_alias}");
                    let normalized_path = format!("ssh-aliases.{}", normalize_token(raw_alias));
                    self.provenance(&raw_path)
                        .or_else(|| self.provenance("ssh-aliases"))
                        .map(|origin| (normalized_path, origin))
                })
                .collect()
        };

        scalar_entries.chain(alias_entries).collect()
    }

    /// Renders the effective merged configuration as YAML with `# <origin>`
    /// comments on every leaf.
    ///
    /// # Errors
    /// Returns [`Failure`] (`unreadable`) if the merged configuration tree cannot
    /// be extracted for rendering.
    pub fn render_annotated_yaml(&self) -> Result<String, Failure> {
        let rendered = self
            .loaded
            .render_annotated_yaml()
            .map_err(|err| Failure::unreadable(err.to_string()))?;
        if self.legacy_env_remaps.is_empty() {
            return Ok(rendered);
        }
        Ok(rendered
            .lines()
            .flat_map(|line| {
                [
                    remap_annotated_line(line, &self.legacy_env_remaps),
                    Cow::Borrowed("\n"),
                ]
            })
            .collect())
    }
}

/// Canonical YAML configuration schema deserialized by `cli-plugin-config`.
///
/// No field carries `#[serde(default)]` so defaults live exclusively in
/// `config/git-worktree-manager.default.yaml` rather than code fallbacks.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
struct RawLayoutConfig {
    repos_root: Option<String>,
    workspaces_root: Option<String>,
    views_symlink: Option<String>,
    ssh_aliases: BTreeMap<String, String>,
}

/// Read-only schema for the deprecated `config.toml` fallback.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyTomlConfig {
    #[serde(default)]
    repos_root: Option<String>,
    #[serde(default)]
    workspaces_root: Option<String>,
    #[serde(default)]
    views_symlink: Option<String>,
    #[serde(default)]
    ssh_aliases: Option<BTreeMap<String, String>>,
}

/// Sparse canonical kebab-case YAML overlay serialized from a legacy TOML file.
///
/// `None` omits the key (preserving shipped defaults provenance), `Some(None)`
/// emits explicit `null` (unsetting the key), and `Some(Some(val))` overrides it.
#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
struct SparseYamlConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    repos_root: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    workspaces_root: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    views_symlink: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ssh_aliases: Option<BTreeMap<String, String>>,
}

struct DiscoveredUserLayer {
    source: ConfigSource,
    label: String,
    yaml: String,
    warning: Option<String>,
}

impl LayoutConfig {
    /// Loads configuration and emits any deprecation warnings via `system.warn`.
    ///
    /// # Errors
    /// Returns [`Failure`] (`unreadable`) if reading, parsing, or validating any
    /// configuration layer fails.
    pub fn load(
        system: &mut impl System,
        overrides: &LayoutOverrides<'_>,
    ) -> Result<Self, Failure> {
        let loaded = Self::load_loaded(
            system,
            &LoadOptions {
                explicit_config: None,
                cli_sets: &[],
                overrides: overrides.clone(),
            },
        )?;
        for warning in &loaded.warnings {
            system.warn(warning);
        }
        Ok(loaded.config)
    }

    /// Loads configuration without emitting stderr warnings (for quiet hooks).
    ///
    /// # Errors
    /// Returns [`Failure`] (`unreadable`) if reading, parsing, or validating any
    /// configuration layer fails.
    pub fn load_silent(
        system: &impl System,
        overrides: &LayoutOverrides<'_>,
    ) -> Result<Self, Failure> {
        Self::load_loaded(
            system,
            &LoadOptions {
                explicit_config: None,
                cli_sets: &[],
                overrides: overrides.clone(),
            },
        )
        .map(|loaded| loaded.config)
    }

    /// Pure read-only loader returning the resolved config, source file,
    /// provenance metadata, and any deprecation warnings.
    ///
    /// # Errors
    /// Returns [`Failure`] (`unreadable`) if reading, parsing, or validating any
    /// configuration layer fails.
    pub fn load_loaded(
        system: &impl System,
        options: &LoadOptions<'_>,
    ) -> Result<LoadedLayout, Failure> {
        let env = system.environment();
        let user_layer = discover_user_layer(system, options.explicit_config)?;
        let effective_env = build_effective_env(env)?;

        let base_spec = LoadSpec::new(
            PROGRAM,
            DEFAULTS_YAML,
            &effective_env.vars,
            options.cli_sets,
        )
        .with_env_key_case(EnvKeyCase::KebabCase);
        let spec = match &user_layer {
            Some(layer) => base_spec.with_user_yaml(NamedYaml {
                label: &layer.label,
                yaml: &layer.yaml,
            }),
            None => base_spec,
        };

        let loaded: Loaded<RawLayoutConfig> =
            load_from(&spec).map_err(|err| Failure::unreadable(err.to_string()))?;

        let resolved = resolve_raw_config(&loaded.value, env)?;
        let config = apply_overrides(resolved, &options.overrides, env);

        let (source, warnings) = match user_layer {
            Some(layer) => (Some(layer.source), layer.warning.into_iter().collect()),
            None => (None, Vec::new()),
        };

        Ok(LoadedLayout {
            config,
            source,
            warnings,
            loaded,
            legacy_env_remaps: effective_env.remaps,
        })
    }
}

fn discover_user_layer(
    system: &impl System,
    explicit_config: Option<&Path>,
) -> Result<Option<DiscoveredUserLayer>, Failure> {
    let env = system.environment();
    if let Some(raw_path) = explicit_config {
        let path = expand_tilde_path(raw_path, env);
        let bytes = system.read_file(&path)?.ok_or_else(|| {
            Failure::unreadable(format!("{}: config file not found", path.display()))
        })?;
        return load_user_bytes(&path, &bytes, None).map(Some);
    }

    if let Some(raw_env) = non_empty_env(env, ENV_CONFIG) {
        let path = expand_tilde_str(&raw_env, env);
        let bytes = system.read_file(&path)?.ok_or_else(|| {
            Failure::unreadable(format!(
                "{}: config file named by {ENV_CONFIG} not found",
                path.display()
            ))
        })?;
        return load_user_bytes(&path, &bytes, None).map(Some);
    }

    if let Some(yaml_path) = names::config_file(env)
        && let Some(bytes) = system.read_file(&yaml_path)?
    {
        return load_yaml_bytes(&yaml_path, &bytes).map(Some);
    }

    if let Some(toml_path) = names::legacy_config_file(env)
        && let Some(bytes) = system.read_file(&toml_path)?
    {
        let replacement = names::config_file(env);
        return load_legacy_toml_bytes(&toml_path, &bytes, replacement.as_deref()).map(Some);
    }

    Ok(None)
}

fn load_user_bytes(
    path: &Path,
    bytes: &[u8],
    replacement: Option<&Path>,
) -> Result<DiscoveredUserLayer, Failure> {
    if is_toml_path(path) {
        load_legacy_toml_bytes(path, bytes, replacement)
    } else {
        load_yaml_bytes(path, bytes)
    }
}

fn load_yaml_bytes(path: &Path, bytes: &[u8]) -> Result<DiscoveredUserLayer, Failure> {
    let text = decode_utf8(path, bytes)?;
    Ok(DiscoveredUserLayer {
        source: ConfigSource::Yaml(path.to_path_buf()),
        label: format!("user: {}", path.display()),
        yaml: text.to_owned(),
        warning: None,
    })
}

fn load_legacy_toml_bytes(
    path: &Path,
    bytes: &[u8],
    replacement: Option<&Path>,
) -> Result<DiscoveredUserLayer, Failure> {
    let text = decode_utf8(path, bytes)?;
    let yaml = legacy_toml_to_yaml(text, path)?;
    let replacement_path = replacement
        .map(Path::to_path_buf)
        .unwrap_or_else(|| path.with_extension("yaml"));
    Ok(DiscoveredUserLayer {
        source: ConfigSource::DeprecatedToml(path.to_path_buf()),
        label: format!("user (deprecated TOML): {}", path.display()),
        yaml,
        warning: Some(toml_deprecation_warning(path, &replacement_path)),
    })
}

fn decode_utf8<'a>(path: &Path, bytes: &'a [u8]) -> Result<&'a str, Failure> {
    std::str::from_utf8(bytes)
        .map_err(|error| Failure::unreadable(format!("{}: invalid UTF-8: {error}", path.display())))
}

fn is_toml_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("toml"))
}

fn toml_deprecation_warning(toml_path: &Path, yaml_replacement: &Path) -> String {
    format!(
        "deprecated TOML config {}: migrate to YAML at {} (read-only config.toml fallback will be removed in a future release)",
        toml_path.display(),
        yaml_replacement.display(),
    )
}

fn legacy_opt_to_sparse(value: Option<String>) -> Option<Option<String>> {
    value.map(|raw| (!raw.trim().is_empty()).then_some(raw))
}

/// Converts a legacy `config.toml` document into a sparse canonical kebab-case
/// YAML document using the `toml` parser and `serde_yaml_ng` serializer.
fn legacy_toml_to_yaml(text: &str, source: &Path) -> Result<String, Failure> {
    let legacy: LegacyTomlConfig = toml::from_str(text)
        .map_err(|error| Failure::unreadable(format!("{}: {error}", source.display())))?;

    let sparse = SparseYamlConfig {
        repos_root: legacy_opt_to_sparse(legacy.repos_root),
        workspaces_root: legacy_opt_to_sparse(legacy.workspaces_root),
        views_symlink: legacy_opt_to_sparse(legacy.views_symlink),
        ssh_aliases: legacy
            .ssh_aliases
            .as_ref()
            .map(|aliases| normalize_ssh_aliases(aliases, Some(source)))
            .transpose()?,
    };

    serde_yaml_ng::to_string(&sparse).map_err(|error| {
        Failure::unreadable(format!(
            "{}: failed to serialize legacy TOML config as YAML: {error}",
            source.display()
        ))
    })
}

fn build_effective_env(env: &Environment) -> Result<EffectiveEnv, Failure> {
    let legacy_entries = LEGACY_ENV_MAPPINGS
        .iter()
        .filter_map(|mapping| {
            non_empty_env(env, mapping.legacy_var).map(|val| {
                let encoded = serde_json::to_string(&val).map_err(|error| {
                    Failure::unreadable(format!(
                        "{}: failed to encode value: {error}",
                        mapping.legacy_var
                    ))
                })?;
                Ok(((mapping.canonical_var.to_owned(), encoded), mapping))
            })
        })
        .collect::<Result<Vec<_>, Failure>>()?;

    let (overrides, remaps): (Vec<_>, Vec<_>) = legacy_entries.into_iter().unzip();
    let vars = env
        .0
        .iter()
        .filter(|(key, val)| !(key.starts_with(ENV_PREFIX) && val.trim().is_empty()))
        .map(|(key, val)| (key.clone(), val.clone()))
        .chain(overrides)
        .collect();

    Ok(EffectiveEnv { vars, remaps })
}

fn remap_annotated_line<'a>(line: &'a str, remaps: &[&'static LegacyEnvMapping]) -> Cow<'a, str> {
    remaps
        .iter()
        .find_map(|remap| {
            let rest = line.strip_prefix(remap.yaml_key)?;
            if !rest.starts_with(": ") {
                return None;
            }
            let prefix = line
                .strip_suffix(remap.canonical_label)
                .and_then(|before_label| before_label.strip_suffix("  # "))?;
            Some(Cow::Owned(format!("{prefix}  # {}", remap.legacy_label)))
        })
        .unwrap_or(Cow::Borrowed(line))
}

fn normalize_token(raw: &str) -> String {
    raw.trim().to_ascii_lowercase()
}

fn normalize_ssh_aliases(
    raw: &BTreeMap<String, String>,
    source: Option<&Path>,
) -> Result<BTreeMap<String, String>, Failure> {
    let prefix = source
        .map(|path| format!("{}: ", path.display()))
        .unwrap_or_default();
    raw.iter()
        .try_fold(BTreeMap::new(), |mut acc, (raw_alias, raw_forge)| {
            let alias = normalize_token(raw_alias);
            let forge = normalize_token(raw_forge);
            if alias.is_empty() || forge.is_empty() {
                return Err(Failure::unreadable(format!(
                    "{prefix}ssh-aliases entries must have non-empty alias and forge"
                )));
            }
            if acc.insert(alias.clone(), forge).is_some() {
                return Err(Failure::unreadable(format!(
                    "{prefix}duplicate ssh-aliases key {alias:?} after lowercase normalization"
                )));
            }
            Ok(acc)
        })
}

fn resolve_raw_config(raw: &RawLayoutConfig, env: &Environment) -> Result<LayoutConfig, Failure> {
    let expand_opt = |opt: &Option<String>| {
        opt.as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(|value| expand_tilde_str(value, env))
    };

    let ssh_aliases = normalize_ssh_aliases(&raw.ssh_aliases, None)?;

    Ok(LayoutConfig {
        repos_root: expand_opt(&raw.repos_root),
        workspaces_root: expand_opt(&raw.workspaces_root),
        views_symlink: expand_opt(&raw.views_symlink),
        ssh_aliases,
    })
}

fn apply_overrides(
    config: LayoutConfig,
    overrides: &LayoutOverrides<'_>,
    env: &Environment,
) -> LayoutConfig {
    let ssh_aliases = match overrides.ssh_aliases {
        Some(aliases) => config
            .ssh_aliases
            .into_iter()
            .chain(
                aliases
                    .iter()
                    .map(|(alias, forge)| (normalize_token(alias), normalize_token(forge))),
            )
            .collect(),
        None => config.ssh_aliases,
    };

    LayoutConfig {
        repos_root: overrides
            .repos_root
            .map(|path| expand_tilde_path(path, env))
            .or(config.repos_root),
        workspaces_root: overrides
            .workspaces_root
            .map(|path| expand_tilde_path(path, env))
            .or(config.workspaces_root),
        views_symlink: overrides
            .views_symlink
            .map(|path| expand_tilde_path(path, env))
            .or(config.views_symlink),
        ssh_aliases,
    }
}

fn non_empty_env(env: &Environment, key: &str) -> Option<String> {
    env.var(key)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn expand_tilde_str(raw: &str, env: &Environment) -> PathBuf {
    expand_tilde(raw, env.home().as_deref())
}

fn expand_tilde_path(path: &Path, env: &Environment) -> PathBuf {
    match path.to_str() {
        Some(text) => expand_tilde_str(text, env),
        None => path.to_path_buf(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system::Fake;

    const USER_FULL_YAML: &str = include_str!("../tests/fixtures/config/user-full.yaml");
    const USER_SPARSE_YAML: &str = include_str!("../tests/fixtures/config/user-sparse.yaml");
    const USER_EMPTY_YAML: &str = include_str!("../tests/fixtures/config/user-empty.yaml");
    const USER_UNSET_YAML: &str = include_str!("../tests/fixtures/config/user-unset.yaml");
    const USER_UNKNOWN_KEY_YAML: &str =
        include_str!("../tests/fixtures/config/user-unknown-key.yaml");
    const USER_DUPLICATE_KEY_YAML: &str =
        include_str!("../tests/fixtures/config/user-duplicate-key.yaml");
    const USER_DUPLICATE_ALIAS_CASE_YAML: &str =
        include_str!("../tests/fixtures/config/user-duplicate-alias-case.yaml");
    const USER_MULTI_DOC_YAML: &str = include_str!("../tests/fixtures/config/user-multi-doc.yaml");
    const USER_EMPTY_ALIAS_YAML: &str =
        include_str!("../tests/fixtures/config/user-empty-alias.yaml");
    const USER_SECRET_TEMPLATE_YAML: &str =
        include_str!("../tests/fixtures/config/user-secret-template.yaml");
    const LEGACY_FULL_TOML: &str = include_str!("../tests/fixtures/config/legacy-full.toml");
    const LEGACY_SPARSE_TOML: &str = include_str!("../tests/fixtures/config/legacy-sparse.toml");
    const LEGACY_UNSET_TOML: &str = include_str!("../tests/fixtures/config/legacy-unset.toml");
    const LEGACY_EMPTY_TOML: &str = include_str!("../tests/fixtures/config/legacy-empty.toml");
    const LEGACY_UNKNOWN_KEY_TOML: &str =
        include_str!("../tests/fixtures/config/legacy-unknown-key.toml");
    const LEGACY_UNKNOWN_SECTION_TOML: &str =
        include_str!("../tests/fixtures/config/legacy-unknown-section.toml");
    const LEGACY_EMPTY_ALIAS_TOML: &str =
        include_str!("../tests/fixtures/config/legacy-empty-alias.toml");

    fn fake_env(pairs: &[(&str, &str)]) -> Fake {
        let env = Environment::from_pairs(pairs.iter().copied());
        Fake::new("2026-12-15T12:00:00Z".parse().expect("time")).with_environment(env)
    }

    #[test]
    fn test_shipped_defaults_parse_cleanly_with_defaults_provenance() {
        let system = fake_env(&[("HOME", "/home/tester")]);
        let loaded = LayoutConfig::load_loaded(&system, &LoadOptions::default()).expect("load");
        assert_eq!(loaded.config, LayoutConfig::default());
        assert_eq!(loaded.source, None);
        assert!(loaded.warnings.is_empty());
        for key in [
            "repos-root",
            "workspaces-root",
            "views-symlink",
            "ssh-aliases",
        ] {
            assert_eq!(
                loaded.provenance(key).as_deref(),
                Some("defaults"),
                "expected defaults provenance for {key}"
            );
        }
        let annotated = loaded.render_annotated_yaml().expect("render");
        assert!(annotated.contains("repos-root: null  # defaults"));
        assert!(annotated.contains("workspaces-root: null  # defaults"));
        assert!(annotated.contains("views-symlink: null  # defaults"));
        assert!(annotated.contains("ssh-aliases: {}  # defaults"));
    }

    #[test]
    fn test_sparse_yaml_merges_with_env_legacy_env_and_cli_precedence_and_provenance() {
        let system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
            ("GIT_WORKTREE_MANAGER__WORKSPACES_ROOT", "~/double-ws"),
            ("GIT_WORKTREE_MANAGER__VIEWS_SYMLINK", "~/double-views"),
            (ENV_WORKSPACES_ROOT, "~/legacy-ws"),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.yaml",
            USER_SPARSE_YAML,
        );

        let cli_sets = vec!["ssh-aliases.cb=codeberg.org".to_owned()];
        let loaded = LayoutConfig::load_loaded(
            &system,
            &LoadOptions {
                explicit_config: None,
                cli_sets: &cli_sets,
                overrides: LayoutOverrides::default(),
            },
        )
        .expect("load");

        assert!(loaded.warnings.is_empty());
        assert_eq!(
            loaded.source,
            Some(ConfigSource::Yaml(PathBuf::from(
                "/home/tester/.config/git-worktree-manager/config.yaml"
            )))
        );
        assert_eq!(
            loaded.config.repos_root,
            Some(PathBuf::from("/home/tester/sparse-repos"))
        );
        assert_eq!(
            loaded.config.workspaces_root,
            Some(PathBuf::from("/home/tester/legacy-ws"))
        );
        assert_eq!(
            loaded.config.views_symlink,
            Some(PathBuf::from("/home/tester/double-views"))
        );
        assert_eq!(
            loaded.config.ssh_aliases.get("gh-work").map(String::as_str),
            Some("github.com")
        );
        assert_eq!(
            loaded.config.ssh_aliases.get("cb").map(String::as_str),
            Some("codeberg.org")
        );

        assert_eq!(
            loaded.provenance("repos-root").as_deref(),
            Some("user: /home/tester/.config/git-worktree-manager/config.yaml")
        );
        assert_eq!(
            loaded.provenance("workspaces-root").as_deref(),
            Some("env: GIT_WORKTREE_MANAGER_WORKSPACES_ROOT")
        );
        assert_eq!(
            loaded.provenance("views-symlink").as_deref(),
            Some("env: GIT_WORKTREE_MANAGER__VIEWS_SYMLINK")
        );
        assert_eq!(
            loaded.provenance("ssh-aliases.cb").as_deref(),
            Some("cli: --set")
        );

        let rendered = loaded.render_annotated_yaml().expect("render");
        assert!(rendered.contains(
            "repos-root: ~/sparse-repos  # user: /home/tester/.config/git-worktree-manager/config.yaml"
        ));
        assert!(
            rendered.contains(
                "workspaces-root: ~/legacy-ws  # env: GIT_WORKTREE_MANAGER_WORKSPACES_ROOT"
            )
        );
        assert!(
            rendered.contains(
                "views-symlink: ~/double-views  # env: GIT_WORKTREE_MANAGER__VIEWS_SYMLINK"
            )
        );
        assert!(rendered.contains("cb: codeberg.org  # cli: --set"));
    }

    #[test]
    fn test_cli_set_overrides_legacy_env_with_cli_provenance() {
        let system = fake_env(&[("HOME", "/home/tester"), (ENV_REPOS_ROOT, "~/legacy-repos")]);
        let cli_sets = vec!["repos-root=/cli/repos".to_owned()];
        let loaded = LayoutConfig::load_loaded(
            &system,
            &LoadOptions {
                explicit_config: None,
                cli_sets: &cli_sets,
                overrides: LayoutOverrides::default(),
            },
        )
        .expect("load");
        assert_eq!(loaded.config.repos_root, Some(PathBuf::from("/cli/repos")));
        assert_eq!(
            loaded.provenance("repos-root").as_deref(),
            Some("cli: --set")
        );
    }

    #[test]
    fn test_yaml_explicit_null_unset_and_case_normalization() {
        let system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.yaml",
            USER_FULL_YAML,
        );
        let loaded = LayoutConfig::load_loaded(&system, &LoadOptions::default()).expect("load");
        assert_eq!(
            loaded.config.ssh_aliases.get("gh-work").map(String::as_str),
            Some("github.com")
        );

        let unset_system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.yaml",
            USER_UNSET_YAML,
        );
        let unset_loaded =
            LayoutConfig::load_loaded(&unset_system, &LoadOptions::default()).expect("load");
        assert_eq!(unset_loaded.config.repos_root, None);
        assert_eq!(
            unset_loaded.config.workspaces_root,
            Some(PathBuf::from("/home/tester/only-workspaces"))
        );
    }

    #[test]
    fn test_layering_cli_over_env_over_deprecated_config_toml_emits_warning() {
        let mut system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
            (ENV_WORKSPACES_ROOT, "~/env-workspaces"),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.toml",
            LEGACY_FULL_TOML,
        );

        let mut cli_aliases = BTreeMap::new();
        cli_aliases.insert("gh-work".to_owned(), "enterprise.example.com".to_owned());
        cli_aliases.insert("cb".to_owned(), "codeberg.org".to_owned());

        let cli_repos = PathBuf::from("/cli/repos");
        let cfg = LayoutConfig::load(
            &mut system,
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
        assert!(
            system.stderr.contains("deprecated TOML config"),
            "stderr: {}",
            system.stderr
        );
        assert!(
            system.stderr.contains("config.yaml"),
            "stderr: {}",
            system.stderr
        );
    }

    #[test]
    fn test_sparse_legacy_toml_preserves_defaults_provenance_without_duplicate_keys() {
        let system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.toml",
            LEGACY_SPARSE_TOML,
        );

        let loaded = LayoutConfig::load_loaded(&system, &LoadOptions::default()).expect("load");
        assert_eq!(
            loaded.source,
            Some(ConfigSource::DeprecatedToml(PathBuf::from(
                "/home/tester/.config/git-worktree-manager/config.toml"
            )))
        );
        assert_eq!(loaded.warnings.len(), 1);
        assert!(loaded.warnings[0].contains("config.yaml"));
        assert_eq!(
            loaded.provenance("repos-root").as_deref(),
            Some("user (deprecated TOML): /home/tester/.config/git-worktree-manager/config.toml")
        );
        assert_eq!(
            loaded.provenance("workspaces-root").as_deref(),
            Some("defaults")
        );
        let rendered = loaded.render_annotated_yaml().expect("render");
        assert!(rendered.contains("repos-root: ~/legacy-repos"));
        assert!(!rendered.contains("repos_root"));
    }

    #[test]
    fn test_config_yaml_wins_silently_over_legacy_config_toml() {
        let mut system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.yaml",
            USER_SPARSE_YAML,
        )
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.toml",
            LEGACY_FULL_TOML,
        );

        let cfg = LayoutConfig::load(&mut system, &LayoutOverrides::default()).expect("load");
        assert_eq!(
            cfg.repos_root,
            Some(PathBuf::from("/home/tester/sparse-repos"))
        );
        assert_eq!(cfg.workspaces_root, None);
        assert_eq!(system.stderr, "");
    }

    #[test]
    fn test_explicit_env_config_path_errors_when_missing() {
        let mut system = fake_env(&[
            ("HOME", "/home/tester"),
            (ENV_CONFIG, "/home/tester/missing.toml"),
        ]);
        let err = LayoutConfig::load(&mut system, &LayoutOverrides::default()).unwrap_err();
        assert!(err.detail.contains("missing.toml"));
    }

    #[test]
    fn test_invalid_yaml_and_legacy_toml_configs_are_rejected() {
        for (name, fixture) in [
            ("unknown-key", USER_UNKNOWN_KEY_YAML),
            ("duplicate-key", USER_DUPLICATE_KEY_YAML),
            ("multi-doc", USER_MULTI_DOC_YAML),
            ("empty-alias", USER_EMPTY_ALIAS_YAML),
        ] {
            let system = fake_env(&[
                ("HOME", "/home/tester"),
                ("XDG_CONFIG_HOME", "/home/tester/.config"),
            ])
            .with_file(
                "/home/tester/.config/git-worktree-manager/config.yaml",
                fixture,
            );
            assert!(
                LayoutConfig::load_loaded(&system, &LoadOptions::default()).is_err(),
                "expected YAML fixture {name} to fail"
            );
        }

        for (name, fixture) in [
            ("legacy-unknown-key", LEGACY_UNKNOWN_KEY_TOML),
            ("legacy-unknown-section", LEGACY_UNKNOWN_SECTION_TOML),
            ("legacy-empty-alias", LEGACY_EMPTY_ALIAS_TOML),
        ] {
            let system = fake_env(&[
                ("HOME", "/home/tester"),
                ("XDG_CONFIG_HOME", "/home/tester/.config"),
            ])
            .with_file(
                "/home/tester/.config/git-worktree-manager/config.toml",
                fixture,
            );
            assert!(
                LayoutConfig::load_loaded(&system, &LoadOptions::default()).is_err(),
                "expected TOML fixture {name} to fail"
            );
        }
    }

    #[test]
    fn test_shipped_defaults_file_matches_schema_one_to_one_and_documents_every_key() {
        let parsed: serde_yaml_ng::Value =
            serde_yaml_ng::from_str(DEFAULTS_YAML).expect("defaults yaml parses");
        let mapping = parsed.as_mapping().expect("defaults yaml is a mapping");
        let keys: std::collections::BTreeSet<&str> = mapping
            .keys()
            .map(|key| key.as_str().expect("string key"))
            .collect();
        let expected: std::collections::BTreeSet<&str> = LEGACY_ENV_MAPPINGS
            .iter()
            .map(|m| m.yaml_key)
            .chain(std::iter::once("ssh-aliases"))
            .collect();
        assert_eq!(keys, expected);

        let lines: Vec<&str> = DEFAULTS_YAML.lines().collect();
        for key in &expected {
            let prefix = format!("{key}:");
            let idx = lines
                .iter()
                .position(|line| line.starts_with(&prefix))
                .expect("top-level key line in defaults yaml");
            assert!(
                idx > 0 && lines[idx - 1].trim_start().starts_with('#'),
                "expected comment directly above {key:?} in shipped defaults"
            );
        }

        for empty_yaml in ["", USER_EMPTY_YAML] {
            let system = fake_env(&[
                ("HOME", "/home/tester"),
                ("XDG_CONFIG_HOME", "/home/tester/.config"),
            ])
            .with_file(
                "/home/tester/.config/git-worktree-manager/config.yaml",
                empty_yaml,
            );
            let loaded = LayoutConfig::load_loaded(&system, &LoadOptions::default()).expect("load");
            assert_eq!(loaded.config, LayoutConfig::default());
            for key in &expected {
                assert_eq!(
                    loaded.provenance(key).as_deref(),
                    Some("defaults"),
                    "empty user YAML should retain defaults provenance for {key}"
                );
            }
        }
    }

    #[test]
    fn test_legacy_toml_empty_and_empty_string_unset() {
        let empty_system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.toml",
            LEGACY_EMPTY_TOML,
        );
        let empty_loaded =
            LayoutConfig::load_loaded(&empty_system, &LoadOptions::default()).expect("load");
        assert_eq!(empty_loaded.config, LayoutConfig::default());
        assert_eq!(empty_loaded.warnings.len(), 1);
        for key in [
            "repos-root",
            "workspaces-root",
            "views-symlink",
            "ssh-aliases",
        ] {
            assert_eq!(empty_loaded.provenance(key).as_deref(), Some("defaults"));
        }

        let unset_system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.toml",
            LEGACY_UNSET_TOML,
        );
        let unset_loaded =
            LayoutConfig::load_loaded(&unset_system, &LoadOptions::default()).expect("load");
        assert_eq!(unset_loaded.config.repos_root, None);
        assert_eq!(
            unset_loaded.config.workspaces_root,
            Some(PathBuf::from("/home/tester/legacy-only-ws"))
        );
    }

    #[test]
    fn test_env_double_underscore_rejects_unknown_key_and_ignores_blank_values() {
        let unknown_system = fake_env(&[
            ("HOME", "/home/tester"),
            ("GIT_WORKTREE_MANAGER__UNKNOWN_KEY", "nope"),
        ]);
        assert!(LayoutConfig::load_loaded(&unknown_system, &LoadOptions::default()).is_err());

        let blank_system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
            ("GIT_WORKTREE_MANAGER__REPOS_ROOT", "   "),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.yaml",
            USER_SPARSE_YAML,
        );
        let loaded =
            LayoutConfig::load_loaded(&blank_system, &LoadOptions::default()).expect("load");
        assert_eq!(
            loaded.config.repos_root,
            Some(PathBuf::from("/home/tester/sparse-repos"))
        );
        assert_eq!(
            loaded.provenance("repos-root").as_deref(),
            Some("user: /home/tester/.config/git-worktree-manager/config.yaml")
        );
    }

    #[test]
    fn test_rejects_case_insensitive_duplicate_ssh_aliases_and_secret_prefixes() {
        let dup_system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.yaml",
            USER_DUPLICATE_ALIAS_CASE_YAML,
        );
        let dup_err = LayoutConfig::load_loaded(&dup_system, &LoadOptions::default()).unwrap_err();
        assert!(
            dup_err.detail.contains("\"gh-work\""),
            "expected quoted colliding alias in error: {}",
            dup_err.detail
        );

        let synthetic = "ghp_syntheticsecretvalue999";
        let secret_yaml = USER_SECRET_TEMPLATE_YAML.replace("TOKEN_PLACEHOLDER", synthetic);
        let secret_system = fake_env(&[
            ("HOME", "/home/tester"),
            ("XDG_CONFIG_HOME", "/home/tester/.config"),
        ])
        .with_file(
            "/home/tester/.config/git-worktree-manager/config.yaml",
            secret_yaml,
        );
        let secret_err =
            LayoutConfig::load_loaded(&secret_system, &LoadOptions::default()).unwrap_err();
        assert!(
            !secret_err.detail.contains(synthetic),
            "secret value must never leak into diagnostics: {}",
            secret_err.detail
        );
    }
}
