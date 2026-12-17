//! Harness-agnostic workspace trust reconciler and pluggable adapter registry.
//!
//! Core reconciliation never hardcodes a single coding harness; instead, each
//! harness is implemented as a [`WorkspaceTrustAdapter`] registered in a
//! [`TrustRegistry`]. Each adapter checks whether its harness is installed,
//! skips cleanly when absent, and idempotently registers or prunes exact
//! workspace paths in its own declarative workspace trust configuration
//! without touching private conversation or history databases.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::system::{Failure, System};

/// Narrow filesystem view passed to [`WorkspaceTrustAdapter`] implementations
/// so the trait remains object-safe for extensible registries.
pub trait TrustFs {
    fn home_dir(&self) -> Option<PathBuf>;
    fn exists(&self, path: &Path) -> Result<bool, Failure>;
    fn read_file(&self, path: &Path) -> Result<Option<Vec<u8>>, Failure>;
    fn write_file(&mut self, path: &Path, bytes: &[u8]) -> Result<(), Failure>;
}

/// Adapts any [`System`] to [`TrustFs`].
pub struct SystemTrustFs<'a, S: System> {
    system: &'a mut S,
}

impl<'a, S: System> SystemTrustFs<'a, S> {
    pub fn new(system: &'a mut S) -> Self {
        Self { system }
    }
}

impl<S: System> TrustFs for SystemTrustFs<'_, S> {
    fn home_dir(&self) -> Option<PathBuf> {
        self.system.environment().home()
    }

    fn exists(&self, path: &Path) -> Result<bool, Failure> {
        Ok(self.system.metadata(path)?.is_some())
    }

    fn read_file(&self, path: &Path) -> Result<Option<Vec<u8>>, Failure> {
        self.system.read_file(path)
    }

    fn write_file(&mut self, path: &Path, bytes: &[u8]) -> Result<(), Failure> {
        self.system.write_file(path, bytes)
    }
}

/// Read-only filesystem view for checking trust satisfaction without mutating.
pub struct ReadOnlyTrustFs<'a, S: System> {
    system: &'a S,
}

impl<'a, S: System> ReadOnlyTrustFs<'a, S> {
    pub fn new(system: &'a S) -> Self {
        Self { system }
    }
}

impl<S: System> TrustFs for ReadOnlyTrustFs<'_, S> {
    fn home_dir(&self) -> Option<PathBuf> {
        self.system.environment().home()
    }

    fn exists(&self, path: &Path) -> Result<bool, Failure> {
        Ok(self.system.metadata(path)?.is_some())
    }

    fn read_file(&self, path: &Path) -> Result<Option<Vec<u8>>, Failure> {
        self.system.read_file(path)
    }

    fn write_file(&mut self, path: &Path, _bytes: &[u8]) -> Result<(), Failure> {
        Err(Failure::step_failed(format!(
            "cannot write {} in read-only trust check",
            path.display()
        )))
    }
}

/// Outcome of running one [`WorkspaceTrustAdapter`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TrustStatus {
    Updated,
    AlreadyTrusted,
    Unchanged,
    SkippedNotInstalled,
}

/// Structured report entry for one adapter invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustAdapterResult {
    pub adapter: String,
    pub status: TrustStatus,
    pub paths_added: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths_removed: Vec<PathBuf>,
}

impl TrustAdapterResult {
    pub fn skipped(adapter: &str) -> Self {
        Self {
            adapter: adapter.to_owned(),
            status: TrustStatus::SkippedNotInstalled,
            paths_added: vec![],
            paths_removed: vec![],
        }
    }

    pub fn already_trusted(adapter: &str) -> Self {
        Self {
            adapter: adapter.to_owned(),
            status: TrustStatus::AlreadyTrusted,
            paths_added: vec![],
            paths_removed: vec![],
        }
    }

    pub fn unchanged(adapter: &str) -> Self {
        Self {
            adapter: adapter.to_owned(),
            status: TrustStatus::Unchanged,
            paths_added: vec![],
            paths_removed: vec![],
        }
    }

    pub fn updated_added(adapter: &str, paths_added: Vec<PathBuf>) -> Self {
        Self {
            adapter: adapter.to_owned(),
            status: TrustStatus::Updated,
            paths_added,
            paths_removed: vec![],
        }
    }

    pub fn updated_removed(adapter: &str, paths_removed: Vec<PathBuf>) -> Self {
        Self {
            adapter: adapter.to_owned(),
            status: TrustStatus::Updated,
            paths_added: vec![],
            paths_removed,
        }
    }
}

/// Pluggable interface for registering and pruning workspace paths with a
/// coding harness's declarative workspace trust configuration.
pub trait WorkspaceTrustAdapter {
    fn name(&self) -> &str;
    fn is_installed(&self, fs: &dyn TrustFs) -> Result<bool, Failure>;
    fn is_trusted(&self, fs: &dyn TrustFs, paths: &[PathBuf]) -> Result<bool, Failure>;
    fn register(
        &self,
        fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<TrustAdapterResult, Failure>;
    fn prune(&self, fs: &mut dyn TrustFs, paths: &[PathBuf])
    -> Result<TrustAdapterResult, Failure>;
}

/// Extensible registry of [`WorkspaceTrustAdapter`] implementations.
pub struct TrustRegistry {
    adapters: Vec<Box<dyn WorkspaceTrustAdapter>>,
}

impl TrustRegistry {
    /// Creates a registry with the provided adapters (enabling custom or
    /// stubbed adapters in tests and future harnesses).
    pub fn new(adapters: Vec<Box<dyn WorkspaceTrustAdapter>>) -> Self {
        Self { adapters }
    }

    /// Creates the default registry with built-in adapters for Antigravity,
    /// Claude Code, and Codex.
    pub fn default_adapters() -> Self {
        Self::new(vec![
            Box::new(AntigravityTrustAdapter::new()),
            Box::new(ClaudeCodeTrustAdapter::new()),
            Box::new(CodexTrustAdapter::new()),
        ])
    }

    /// Adds an additional adapter to the registry.
    pub fn register_adapter(&mut self, adapter: Box<dyn WorkspaceTrustAdapter>) {
        self.adapters.push(adapter);
    }

    /// Returns true if every installed adapter already trusts every path in `paths`.
    pub fn all_installed_trusted(
        &self,
        fs: &dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<bool, Failure> {
        for adapter in &self.adapters {
            if !adapter.is_installed(fs)? {
                continue;
            }
            if !adapter.is_trusted(fs, paths)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// Returns true if at least one installed adapter already trusts at least
    /// one path in `candidate_paths`. Returns false when `candidate_paths` is
    /// empty or no harness trusts the parent checkout.
    pub fn any_installed_trusts_any(
        &self,
        fs: &dyn TrustFs,
        candidate_paths: &[PathBuf],
    ) -> Result<bool, Failure> {
        if candidate_paths.is_empty() {
            return Ok(false);
        }
        for adapter in &self.adapters {
            if !adapter.is_installed(fs)? {
                continue;
            }
            for candidate in candidate_paths {
                if adapter.is_trusted(fs, std::slice::from_ref(candidate))? {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    /// Reconciles workspace trust across every registered adapter, skipping
    /// harnesses that are not installed.
    pub fn reconcile(
        &self,
        fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<Vec<TrustAdapterResult>, Failure> {
        let mut results = Vec::with_capacity(self.adapters.len());
        for adapter in &self.adapters {
            if !adapter.is_installed(fs)? {
                results.push(TrustAdapterResult::skipped(adapter.name()));
                continue;
            }
            results.push(adapter.register(fs, paths)?);
        }
        Ok(results)
    }

    /// Registers `worktree_path` across installed harnesses only when the parent
    /// checkout (any path in `parent_paths`) is already trusted by at least one
    /// installed harness. Returns `Ok(None)` without mutating anything when the
    /// parent repository is untrusted (such as a fork or third-party checkout).
    pub fn register_if_parent_trusted(
        &self,
        fs: &mut dyn TrustFs,
        parent_paths: &[PathBuf],
        worktree_path: &Path,
    ) -> Result<Option<Vec<TrustAdapterResult>>, Failure> {
        if !self.any_installed_trusts_any(fs, parent_paths)? {
            return Ok(None);
        }
        self.reconcile(fs, &[worktree_path.to_path_buf()]).map(Some)
    }

    /// Prunes exact `paths` from every installed adapter's trust configuration,
    /// leaving parent repositories and unrelated entries intact.
    pub fn prune(
        &self,
        fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<Vec<TrustAdapterResult>, Failure> {
        if paths.is_empty() {
            return Ok(Vec::new());
        }
        let mut results = Vec::with_capacity(self.adapters.len());
        for adapter in &self.adapters {
            if !adapter.is_installed(fs)? {
                results.push(TrustAdapterResult::skipped(adapter.name()));
                continue;
            }
            results.push(adapter.prune(fs, paths)?);
        }
        Ok(results)
    }
}

// Built-in adapters -----------------------------------------------------------

/// Antigravity adapter: manages `trustedWorkspaces` in
/// `~/.gemini/antigravity-cli/settings.json` (or an injected path).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AntigravityTrustAdapter {
    settings_path: Option<PathBuf>,
}

impl AntigravityTrustAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self {
            settings_path: Some(path.into()),
        }
    }

    fn default_config_dir(fs: &dyn TrustFs) -> Option<PathBuf> {
        Some(fs.home_dir()?.join(".gemini").join("antigravity-cli"))
    }

    fn resolve_settings_path(&self, fs: &dyn TrustFs) -> Option<PathBuf> {
        match &self.settings_path {
            Some(path) => Some(path.clone()),
            None => Some(Self::default_config_dir(fs)?.join("settings.json")),
        }
    }
}

impl WorkspaceTrustAdapter for AntigravityTrustAdapter {
    fn name(&self) -> &str {
        "antigravity"
    }

    fn is_installed(&self, fs: &dyn TrustFs) -> Result<bool, Failure> {
        if let Some(settings) = &self.settings_path {
            if fs.exists(settings)? {
                return Ok(true);
            }
            return match settings.parent() {
                Some(dir) if !dir.as_os_str().is_empty() => fs.exists(dir),
                _ => Ok(false),
            };
        }
        let Some(dir) = Self::default_config_dir(fs) else {
            return Ok(false);
        };
        let Some(settings) = self.resolve_settings_path(fs) else {
            return Ok(false);
        };
        Ok(fs.exists(&dir)? || fs.exists(&settings)?)
    }

    fn is_trusted(&self, fs: &dyn TrustFs, paths: &[PathBuf]) -> Result<bool, Failure> {
        let Some(settings) = self.resolve_settings_path(fs) else {
            return Ok(false);
        };
        let Some(bytes) = fs.read_file(&settings)? else {
            return Ok(false);
        };
        antigravity_is_trusted(&bytes, paths, &settings)
    }

    fn register(
        &self,
        fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<TrustAdapterResult, Failure> {
        let Some(settings) = self.resolve_settings_path(fs) else {
            return Ok(TrustAdapterResult::skipped(self.name()));
        };
        let existing = fs.read_file(&settings)?;
        let (encoded, added) = antigravity_register(existing.as_deref(), paths, &settings)?;
        let Some(encoded) = encoded else {
            return Ok(TrustAdapterResult::already_trusted(self.name()));
        };
        fs.write_file(&settings, &encoded)?;
        Ok(TrustAdapterResult::updated_added(self.name(), added))
    }

    fn prune(
        &self,
        fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<TrustAdapterResult, Failure> {
        let Some(settings) = self.resolve_settings_path(fs) else {
            return Ok(TrustAdapterResult::skipped(self.name()));
        };
        let Some(bytes) = fs.read_file(&settings)? else {
            return Ok(TrustAdapterResult::unchanged(self.name()));
        };
        let (encoded, removed) = antigravity_prune(&bytes, paths, &settings)?;
        let Some(encoded) = encoded else {
            return Ok(TrustAdapterResult::unchanged(self.name()));
        };
        fs.write_file(&settings, &encoded)?;
        Ok(TrustAdapterResult::updated_removed(self.name(), removed))
    }
}

/// Claude Code adapter: manages `projects.<path>.hasTrustDialogAccepted` in
/// `~/.claude.json` (or an injected path). Strictly a no-op when the file does
/// not exist, so it never synthesizes an uninitialized `~/.claude.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClaudeCodeTrustAdapter {
    config_path: Option<PathBuf>,
}

impl ClaudeCodeTrustAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self {
            config_path: Some(path.into()),
        }
    }

    fn resolve_config_path(&self, fs: &dyn TrustFs) -> Option<PathBuf> {
        match &self.config_path {
            Some(path) => Some(path.clone()),
            None => Some(fs.home_dir()?.join(".claude.json")),
        }
    }
}

impl WorkspaceTrustAdapter for ClaudeCodeTrustAdapter {
    fn name(&self) -> &str {
        "claude-code"
    }

    fn is_installed(&self, fs: &dyn TrustFs) -> Result<bool, Failure> {
        let Some(file) = self.resolve_config_path(fs) else {
            return Ok(false);
        };
        fs.exists(&file)
    }

    fn is_trusted(&self, fs: &dyn TrustFs, paths: &[PathBuf]) -> Result<bool, Failure> {
        let Some(file) = self.resolve_config_path(fs) else {
            return Ok(false);
        };
        let Some(bytes) = fs.read_file(&file)? else {
            return Ok(false);
        };
        claude_is_trusted(&bytes, paths, &file)
    }

    fn register(
        &self,
        fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<TrustAdapterResult, Failure> {
        let Some(file) = self.resolve_config_path(fs) else {
            return Ok(TrustAdapterResult::skipped(self.name()));
        };
        let Some(bytes) = fs.read_file(&file)? else {
            return Ok(TrustAdapterResult::skipped(self.name()));
        };
        let (encoded, added) = claude_register(&bytes, paths, &file)?;
        let Some(encoded) = encoded else {
            return Ok(TrustAdapterResult::already_trusted(self.name()));
        };
        fs.write_file(&file, &encoded)?;
        Ok(TrustAdapterResult::updated_added(self.name(), added))
    }

    fn prune(
        &self,
        fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<TrustAdapterResult, Failure> {
        let Some(file) = self.resolve_config_path(fs) else {
            return Ok(TrustAdapterResult::skipped(self.name()));
        };
        let Some(bytes) = fs.read_file(&file)? else {
            return Ok(TrustAdapterResult::skipped(self.name()));
        };
        let (encoded, removed) = claude_prune(&bytes, paths, &file)?;
        let Some(encoded) = encoded else {
            return Ok(TrustAdapterResult::unchanged(self.name()));
        };
        fs.write_file(&file, &encoded)?;
        Ok(TrustAdapterResult::updated_removed(self.name(), removed))
    }
}

/// Codex adapter: manages `projects."<path>".trust_level = "trusted"` in
/// `~/.codex/config.toml` (or an injected path).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CodexTrustAdapter {
    config_path: Option<PathBuf>,
}

impl CodexTrustAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_path(path: impl Into<PathBuf>) -> Self {
        Self {
            config_path: Some(path.into()),
        }
    }

    fn default_codex_dir(fs: &dyn TrustFs) -> Option<PathBuf> {
        Some(fs.home_dir()?.join(".codex"))
    }

    fn resolve_config_path(&self, fs: &dyn TrustFs) -> Option<PathBuf> {
        match &self.config_path {
            Some(path) => Some(path.clone()),
            None => Some(Self::default_codex_dir(fs)?.join("config.toml")),
        }
    }
}

impl WorkspaceTrustAdapter for CodexTrustAdapter {
    fn name(&self) -> &str {
        "codex"
    }

    fn is_installed(&self, fs: &dyn TrustFs) -> Result<bool, Failure> {
        if let Some(file) = &self.config_path {
            if fs.exists(file)? {
                return Ok(true);
            }
            return match file.parent() {
                Some(dir) if !dir.as_os_str().is_empty() => fs.exists(dir),
                _ => Ok(false),
            };
        }
        let Some(dir) = Self::default_codex_dir(fs) else {
            return Ok(false);
        };
        let Some(file) = self.resolve_config_path(fs) else {
            return Ok(false);
        };
        Ok(fs.exists(&dir)? || fs.exists(&file)?)
    }

    fn is_trusted(&self, fs: &dyn TrustFs, paths: &[PathBuf]) -> Result<bool, Failure> {
        let Some(file) = self.resolve_config_path(fs) else {
            return Ok(false);
        };
        let Some(bytes) = fs.read_file(&file)? else {
            return Ok(false);
        };
        let text = String::from_utf8_lossy(&bytes);
        Ok(paths.iter().all(|path| codex_toml_is_trusted(&text, path)))
    }

    fn register(
        &self,
        fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<TrustAdapterResult, Failure> {
        let Some(file) = self.resolve_config_path(fs) else {
            return Ok(TrustAdapterResult::skipped(self.name()));
        };
        let existing = fs
            .read_file(&file)?
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();

        let (updated, added) = codex_toml_upsert(&existing, paths);
        if added.is_empty() {
            return Ok(TrustAdapterResult::already_trusted(self.name()));
        }

        fs.write_file(&file, updated.as_bytes())?;
        Ok(TrustAdapterResult::updated_added(self.name(), added))
    }

    fn prune(
        &self,
        fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<TrustAdapterResult, Failure> {
        let Some(file) = self.resolve_config_path(fs) else {
            return Ok(TrustAdapterResult::skipped(self.name()));
        };
        let Some(bytes) = fs.read_file(&file)? else {
            return Ok(TrustAdapterResult::unchanged(self.name()));
        };
        let existing = String::from_utf8_lossy(&bytes);
        let (updated, removed) = codex_toml_prune(&existing, paths);
        if removed.is_empty() {
            return Ok(TrustAdapterResult::unchanged(self.name()));
        }

        fs.write_file(&file, updated.as_bytes())?;
        Ok(TrustAdapterResult::updated_removed(self.name(), removed))
    }
}

// Pure core transformations ---------------------------------------------------

fn matches_any_path(entry: &str, paths: &[PathBuf]) -> bool {
    let candidate = Path::new(entry);
    paths.iter().any(|target| target.as_path() == candidate)
}

fn parse_json_object(bytes: &[u8], source: &Path) -> Result<Map<String, Value>, Failure> {
    serde_json::from_slice::<Value>(bytes)
        .map_err(|error| Failure::unreadable(format!("{}: {error}", source.display())))?
        .as_object()
        .cloned()
        .ok_or_else(|| Failure::unreadable(format!("{}: expected JSON object", source.display())))
}

fn encode_json_object(root: Map<String, Value>) -> Result<Vec<u8>, Failure> {
    let mut encoded = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|error| Failure::step_failed(format!("JSON: {error}")))?;
    encoded.push('\n');
    Ok(encoded.into_bytes())
}

fn antigravity_is_trusted(bytes: &[u8], paths: &[PathBuf], source: &Path) -> Result<bool, Failure> {
    let root: Value = serde_json::from_slice(bytes)
        .map_err(|error| Failure::unreadable(format!("{}: {error}", source.display())))?;
    let Some(list) = root.get("trustedWorkspaces").and_then(Value::as_array) else {
        return Ok(false);
    };
    Ok(paths.iter().all(|path| {
        list.iter()
            .filter_map(Value::as_str)
            .any(|entry| Path::new(entry) == path.as_path())
    }))
}

fn antigravity_register(
    existing: Option<&[u8]>,
    paths: &[PathBuf],
    source: &Path,
) -> Result<(Option<Vec<u8>>, Vec<PathBuf>), Failure> {
    let mut root = match existing {
        Some(bytes) => parse_json_object(bytes, source)?,
        None => Map::new(),
    };
    let list = root
        .entry("trustedWorkspaces".to_owned())
        .or_insert_with(|| Value::Array(Vec::new()));
    let array = list.as_array_mut().ok_or_else(|| {
        Failure::unreadable(format!(
            "{}: trustedWorkspaces must be a JSON array",
            source.display()
        ))
    })?;

    let mut added = Vec::new();
    for path in paths {
        let already = array
            .iter()
            .filter_map(Value::as_str)
            .any(|entry| Path::new(entry) == path.as_path());
        if !already {
            array.push(Value::String(path.to_string_lossy().into_owned()));
            added.push(path.clone());
        }
    }

    if added.is_empty() {
        return Ok((None, added));
    }
    Ok((Some(encode_json_object(root)?), added))
}

fn antigravity_prune(
    bytes: &[u8],
    paths: &[PathBuf],
    source: &Path,
) -> Result<(Option<Vec<u8>>, Vec<PathBuf>), Failure> {
    let mut root = parse_json_object(bytes, source)?;
    let Some(list) = root.get_mut("trustedWorkspaces") else {
        return Ok((None, vec![]));
    };
    let array = list.as_array_mut().ok_or_else(|| {
        Failure::unreadable(format!(
            "{}: trustedWorkspaces must be a JSON array",
            source.display()
        ))
    })?;

    let mut removed = Vec::new();
    array.retain(|entry| {
        let Some(text) = entry.as_str() else {
            return true;
        };
        if matches_any_path(text, paths) {
            removed.push(PathBuf::from(text));
            false
        } else {
            true
        }
    });

    if removed.is_empty() {
        return Ok((None, removed));
    }
    Ok((Some(encode_json_object(root)?), removed))
}

fn claude_is_trusted(bytes: &[u8], paths: &[PathBuf], source: &Path) -> Result<bool, Failure> {
    let root: Value = serde_json::from_slice(bytes)
        .map_err(|error| Failure::unreadable(format!("{}: {error}", source.display())))?;
    let Some(projects) = root.get("projects").and_then(Value::as_object) else {
        return Ok(false);
    };
    Ok(paths.iter().all(|path| {
        projects.iter().any(|(key, entry)| {
            Path::new(key) == path.as_path()
                && entry.get("hasTrustDialogAccepted").and_then(Value::as_bool) == Some(true)
        })
    }))
}

fn claude_register(
    bytes: &[u8],
    paths: &[PathBuf],
    source: &Path,
) -> Result<(Option<Vec<u8>>, Vec<PathBuf>), Failure> {
    let mut root = parse_json_object(bytes, source)?;
    let projects_val = root
        .entry("projects".to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    let projects = projects_val.as_object_mut().ok_or_else(|| {
        Failure::unreadable(format!(
            "{}: projects must be a JSON object",
            source.display()
        ))
    })?;

    let mut added = Vec::new();
    for path in paths {
        let existing_key = projects
            .keys()
            .find(|key| Path::new(key.as_str()) == path.as_path())
            .cloned();
        let key = existing_key.unwrap_or_else(|| path.to_string_lossy().into_owned());
        let entry_val = projects
            .entry(key)
            .or_insert_with(|| Value::Object(Map::new()));
        let entry = entry_val.as_object_mut().ok_or_else(|| {
            Failure::unreadable(format!(
                "{}: project entry must be a JSON object",
                source.display()
            ))
        })?;
        let already = entry.get("hasTrustDialogAccepted").and_then(Value::as_bool) == Some(true);
        if !already {
            entry.insert("hasTrustDialogAccepted".to_owned(), Value::Bool(true));
            added.push(path.clone());
        }
    }

    if added.is_empty() {
        return Ok((None, added));
    }
    Ok((Some(encode_json_object(root)?), added))
}

fn claude_prune(
    bytes: &[u8],
    paths: &[PathBuf],
    source: &Path,
) -> Result<(Option<Vec<u8>>, Vec<PathBuf>), Failure> {
    let mut root = parse_json_object(bytes, source)?;
    let Some(projects_val) = root.get_mut("projects") else {
        return Ok((None, vec![]));
    };
    let projects = projects_val.as_object_mut().ok_or_else(|| {
        Failure::unreadable(format!(
            "{}: projects must be a JSON object",
            source.display()
        ))
    })?;

    let keys_to_remove: Vec<String> = projects
        .keys()
        .filter(|key| matches_any_path(key, paths))
        .cloned()
        .collect();
    if keys_to_remove.is_empty() {
        return Ok((None, vec![]));
    }
    let mut removed = Vec::with_capacity(keys_to_remove.len());
    for key in keys_to_remove {
        projects.remove(&key);
        removed.push(PathBuf::from(key));
    }
    Ok((Some(encode_json_object(root)?), removed))
}

fn toml_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn toml_unescape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.next() {
                Some('\\') => out.push('\\'),
                Some('"') => out.push('"'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn codex_section_header(path: &Path) -> String {
    format!("[projects.\"{}\"]", toml_escape(&path.to_string_lossy()))
}

fn codex_section_path(trimmed: &str) -> Option<PathBuf> {
    let inner = trimmed.strip_prefix("[projects.\"")?.strip_suffix("\"]")?;
    Some(PathBuf::from(toml_unescape(inner)))
}

fn codex_toml_is_trusted(text: &str, path: &Path) -> bool {
    let mut in_section = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_section = codex_section_path(trimmed).as_deref() == Some(path);
            continue;
        }
        if in_section
            && let Some((key, val)) = trimmed.split_once('=')
            && key.trim() == "trust_level"
            && val.trim().trim_matches('"') == "trusted"
        {
            return true;
        }
    }
    false
}

fn codex_toml_upsert(existing: &str, paths: &[PathBuf]) -> (String, Vec<PathBuf>) {
    let mut content = existing.to_owned();
    let mut added = Vec::new();
    for path in paths {
        if codex_toml_is_trusted(&content, path) {
            continue;
        }
        let header = codex_section_header(path);
        if content
            .lines()
            .any(|line| codex_section_path(line.trim()).as_deref() == Some(path.as_path()))
        {
            // Section exists without `trust_level = "trusted"`: update or insert inside section.
            let mut out = Vec::new();
            let mut in_section = false;
            let mut wrote_key = false;
            for line in content.lines() {
                let trimmed = line.trim();
                if trimmed.starts_with('[') && trimmed.ends_with(']') {
                    if in_section && !wrote_key {
                        out.push("trust_level = \"trusted\"".to_owned());
                        wrote_key = true;
                    }
                    in_section = codex_section_path(trimmed).as_deref() == Some(path.as_path());
                    out.push(line.to_owned());
                    continue;
                }
                if in_section
                    && let Some((key, _)) = trimmed.split_once('=')
                    && key.trim() == "trust_level"
                {
                    out.push("trust_level = \"trusted\"".to_owned());
                    wrote_key = true;
                    continue;
                }
                out.push(line.to_owned());
            }
            if in_section && !wrote_key {
                out.push("trust_level = \"trusted\"".to_owned());
            }
            content = format!("{}\n", out.join("\n"));
        } else {
            if !content.is_empty() && !content.ends_with('\n') {
                content.push('\n');
            }
            if !content.is_empty() {
                content.push('\n');
            }
            content.push_str(&format!("{header}\ntrust_level = \"trusted\"\n"));
        }
        added.push(path.clone());
    }
    (content, added)
}

fn codex_toml_prune(existing: &str, paths: &[PathBuf]) -> (String, Vec<PathBuf>) {
    let mut preamble: Vec<&str> = Vec::new();
    let mut sections: Vec<(&str, Vec<&str>)> = Vec::new();
    for line in existing.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            sections.push((line, Vec::new()));
        } else if let Some((_, body)) = sections.last_mut() {
            body.push(line);
        } else {
            preamble.push(line);
        }
    }

    let mut out: Vec<&str> = preamble;
    let mut removed: Vec<PathBuf> = Vec::new();

    for (header, body) in sections {
        let matched = codex_section_path(header.trim())
            .filter(|section_path| paths.iter().any(|target| target == section_path));
        let Some(section_path) = matched else {
            out.push(header);
            out.extend(body);
            continue;
        };

        let has_other_keys = body.iter().any(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                return false;
            }
            !matches!(
                trimmed.split_once('='),
                Some((key, _)) if key.trim() == "trust_level"
            )
        });

        if !has_other_keys {
            removed.push(section_path);
            continue;
        }

        // Preserve unrelated settings inside the section, removing only `trust_level`.
        let mut stripped_trust = false;
        out.push(header);
        for line in body {
            let trimmed = line.trim();
            if matches!(
                trimmed.split_once('='),
                Some((key, _)) if key.trim() == "trust_level"
            ) {
                stripped_trust = true;
                continue;
            }
            out.push(line);
        }
        if stripped_trust {
            removed.push(section_path);
        }
    }

    if removed.is_empty() {
        return (existing.to_owned(), removed);
    }

    while out.last().is_some_and(|line| line.trim().is_empty()) {
        out.pop();
    }
    let rendered = if out.is_empty() {
        String::new()
    } else {
        format!("{}\n", out.join("\n"))
    };
    (rendered, removed)
}
