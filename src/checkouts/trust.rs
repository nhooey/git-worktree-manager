//! Harness-agnostic workspace trust reconciler and pluggable adapter registry.
//!
//! Core reconciliation never hardcodes a single coding harness; instead, each
//! harness is implemented as a [`WorkspaceTrustAdapter`] registered in a
//! [`TrustRegistry`]. Each adapter checks whether its harness is installed,
//! skips cleanly when absent, and idempotently registers canonical checkout
//! paths in its own declarative workspace trust configuration without touching
//! private conversation or history databases.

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
    SkippedNotInstalled,
}

/// Structured report entry for one adapter invocation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrustAdapterResult {
    pub adapter: String,
    pub status: TrustStatus,
    pub paths_added: Vec<PathBuf>,
}

/// Pluggable interface for registering canonical checkout paths with a coding
/// harness's declarative workspace trust configuration.
pub trait WorkspaceTrustAdapter {
    fn name(&self) -> &str;
    fn is_installed(&self, fs: &dyn TrustFs) -> Result<bool, Failure>;
    fn is_trusted(&self, fs: &dyn TrustFs, paths: &[PathBuf]) -> Result<bool, Failure>;
    fn register(
        &self,
        fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<TrustAdapterResult, Failure>;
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
            Box::new(AntigravityTrustAdapter),
            Box::new(ClaudeCodeTrustAdapter),
            Box::new(CodexTrustAdapter),
        ])
    }

    /// Adds an additional adapter to the registry.
    pub fn register_adapter(&mut self, adapter: Box<dyn WorkspaceTrustAdapter>) {
        self.adapters.push(adapter);
    }

    /// Returns true if every installed adapter already trusts `paths`.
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
                results.push(TrustAdapterResult {
                    adapter: adapter.name().to_owned(),
                    status: TrustStatus::SkippedNotInstalled,
                    paths_added: vec![],
                });
                continue;
            }
            results.push(adapter.register(fs, paths)?);
        }
        Ok(results)
    }
}

// Built-in adapters -----------------------------------------------------------

/// Antigravity adapter: manages `trustedWorkspaces` in
/// `~/.gemini/antigravity-cli/settings.json`.
pub struct AntigravityTrustAdapter;

impl AntigravityTrustAdapter {
    fn config_dir(fs: &dyn TrustFs) -> Option<PathBuf> {
        Some(fs.home_dir()?.join(".gemini").join("antigravity-cli"))
    }

    fn settings_path(fs: &dyn TrustFs) -> Option<PathBuf> {
        Some(Self::config_dir(fs)?.join("settings.json"))
    }
}

impl WorkspaceTrustAdapter for AntigravityTrustAdapter {
    fn name(&self) -> &str {
        "antigravity"
    }

    fn is_installed(&self, fs: &dyn TrustFs) -> Result<bool, Failure> {
        let Some(dir) = Self::config_dir(fs) else {
            return Ok(false);
        };
        let Some(settings) = Self::settings_path(fs) else {
            return Ok(false);
        };
        Ok(fs.exists(&dir)? || fs.exists(&settings)?)
    }

    fn is_trusted(&self, fs: &dyn TrustFs, paths: &[PathBuf]) -> Result<bool, Failure> {
        let Some(settings) = Self::settings_path(fs) else {
            return Ok(false);
        };
        let Some(bytes) = fs.read_file(&settings)? else {
            return Ok(false);
        };
        let root: Value = serde_json::from_slice(&bytes)
            .map_err(|error| Failure::unreadable(format!("{}: {error}", settings.display())))?;
        let Some(list) = root.get("trustedWorkspaces").and_then(Value::as_array) else {
            return Ok(false);
        };
        Ok(paths.iter().all(|path| {
            let text = path.to_string_lossy();
            list.iter()
                .any(|entry| entry.as_str() == Some(text.as_ref()))
        }))
    }

    fn register(
        &self,
        fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<TrustAdapterResult, Failure> {
        let Some(settings) = Self::settings_path(fs) else {
            return Ok(TrustAdapterResult {
                adapter: self.name().to_owned(),
                status: TrustStatus::SkippedNotInstalled,
                paths_added: vec![],
            });
        };
        let mut root: Map<String, Value> = match fs.read_file(&settings)? {
            Some(bytes) => serde_json::from_slice::<Value>(&bytes)
                .map_err(|error| Failure::unreadable(format!("{}: {error}", settings.display())))?
                .as_object()
                .cloned()
                .ok_or_else(|| {
                    Failure::unreadable(format!("{}: expected JSON object", settings.display()))
                })?,
            None => Map::new(),
        };
        let list = root
            .entry("trustedWorkspaces".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        let array = list.as_array_mut().ok_or_else(|| {
            Failure::unreadable(format!(
                "{}: trustedWorkspaces must be a JSON array",
                settings.display()
            ))
        })?;

        let mut added = Vec::new();
        for path in paths {
            let text = path.to_string_lossy().into_owned();
            if !array
                .iter()
                .any(|entry| entry.as_str() == Some(text.as_str()))
            {
                array.push(Value::String(text));
                added.push(path.clone());
            }
        }

        if added.is_empty() {
            return Ok(TrustAdapterResult {
                adapter: self.name().to_owned(),
                status: TrustStatus::AlreadyTrusted,
                paths_added: vec![],
            });
        }

        let mut encoded = serde_json::to_string_pretty(&Value::Object(root))
            .map_err(|error| Failure::step_failed(format!("JSON: {error}")))?;
        encoded.push('\n');
        fs.write_file(&settings, encoded.as_bytes())?;
        Ok(TrustAdapterResult {
            adapter: self.name().to_owned(),
            status: TrustStatus::Updated,
            paths_added: added,
        })
    }
}

/// Claude Code adapter: manages `projects.<path>.hasTrustDialogAccepted` in
/// `~/.claude.json`.
pub struct ClaudeCodeTrustAdapter;

impl ClaudeCodeTrustAdapter {
    fn config_path(fs: &dyn TrustFs) -> Option<PathBuf> {
        Some(fs.home_dir()?.join(".claude.json"))
    }

    fn claude_dir(fs: &dyn TrustFs) -> Option<PathBuf> {
        Some(fs.home_dir()?.join(".claude"))
    }
}

impl WorkspaceTrustAdapter for ClaudeCodeTrustAdapter {
    fn name(&self) -> &str {
        "claude-code"
    }

    fn is_installed(&self, fs: &dyn TrustFs) -> Result<bool, Failure> {
        let Some(file) = Self::config_path(fs) else {
            return Ok(false);
        };
        let Some(dir) = Self::claude_dir(fs) else {
            return Ok(false);
        };
        Ok(fs.exists(&file)? || fs.exists(&dir)?)
    }

    fn is_trusted(&self, fs: &dyn TrustFs, paths: &[PathBuf]) -> Result<bool, Failure> {
        let Some(file) = Self::config_path(fs) else {
            return Ok(false);
        };
        let Some(bytes) = fs.read_file(&file)? else {
            return Ok(false);
        };
        let root: Value = serde_json::from_slice(&bytes)
            .map_err(|error| Failure::unreadable(format!("{}: {error}", file.display())))?;
        let Some(projects) = root.get("projects").and_then(Value::as_object) else {
            return Ok(false);
        };
        Ok(paths.iter().all(|path| {
            let key = path.to_string_lossy();
            projects
                .get(key.as_ref())
                .and_then(|entry| entry.get("hasTrustDialogAccepted"))
                .and_then(Value::as_bool)
                == Some(true)
        }))
    }

    fn register(
        &self,
        fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<TrustAdapterResult, Failure> {
        let Some(file) = Self::config_path(fs) else {
            return Ok(TrustAdapterResult {
                adapter: self.name().to_owned(),
                status: TrustStatus::SkippedNotInstalled,
                paths_added: vec![],
            });
        };
        let mut root: Map<String, Value> = match fs.read_file(&file)? {
            Some(bytes) => serde_json::from_slice::<Value>(&bytes)
                .map_err(|error| Failure::unreadable(format!("{}: {error}", file.display())))?
                .as_object()
                .cloned()
                .ok_or_else(|| {
                    Failure::unreadable(format!("{}: expected JSON object", file.display()))
                })?,
            None => Map::new(),
        };
        let projects_val = root
            .entry("projects".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        let projects = projects_val.as_object_mut().ok_or_else(|| {
            Failure::unreadable(format!(
                "{}: projects must be a JSON object",
                file.display()
            ))
        })?;

        let mut added = Vec::new();
        for path in paths {
            let key = path.to_string_lossy().into_owned();
            let entry_val = projects
                .entry(key)
                .or_insert_with(|| Value::Object(Map::new()));
            let entry = entry_val.as_object_mut().ok_or_else(|| {
                Failure::unreadable(format!(
                    "{}: project entry must be a JSON object",
                    file.display()
                ))
            })?;
            let already =
                entry.get("hasTrustDialogAccepted").and_then(Value::as_bool) == Some(true);
            if !already {
                entry.insert("hasTrustDialogAccepted".to_owned(), Value::Bool(true));
                added.push(path.clone());
            }
        }

        if added.is_empty() {
            return Ok(TrustAdapterResult {
                adapter: self.name().to_owned(),
                status: TrustStatus::AlreadyTrusted,
                paths_added: vec![],
            });
        }

        let mut encoded = serde_json::to_string_pretty(&Value::Object(root))
            .map_err(|error| Failure::step_failed(format!("JSON: {error}")))?;
        encoded.push('\n');
        fs.write_file(&file, encoded.as_bytes())?;
        Ok(TrustAdapterResult {
            adapter: self.name().to_owned(),
            status: TrustStatus::Updated,
            paths_added: added,
        })
    }
}

/// Codex adapter: manages `projects."<path>".trust_level = "trusted"` in
/// `~/.codex/config.toml`.
pub struct CodexTrustAdapter;

impl CodexTrustAdapter {
    fn codex_dir(fs: &dyn TrustFs) -> Option<PathBuf> {
        Some(fs.home_dir()?.join(".codex"))
    }

    fn config_path(fs: &dyn TrustFs) -> Option<PathBuf> {
        Some(Self::codex_dir(fs)?.join("config.toml"))
    }
}

impl WorkspaceTrustAdapter for CodexTrustAdapter {
    fn name(&self) -> &str {
        "codex"
    }

    fn is_installed(&self, fs: &dyn TrustFs) -> Result<bool, Failure> {
        let Some(dir) = Self::codex_dir(fs) else {
            return Ok(false);
        };
        let Some(file) = Self::config_path(fs) else {
            return Ok(false);
        };
        Ok(fs.exists(&dir)? || fs.exists(&file)?)
    }

    fn is_trusted(&self, fs: &dyn TrustFs, paths: &[PathBuf]) -> Result<bool, Failure> {
        let Some(file) = Self::config_path(fs) else {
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
        let Some(file) = Self::config_path(fs) else {
            return Ok(TrustAdapterResult {
                adapter: self.name().to_owned(),
                status: TrustStatus::SkippedNotInstalled,
                paths_added: vec![],
            });
        };
        let existing = fs
            .read_file(&file)?
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_default();

        let (updated, added) = codex_toml_upsert(&existing, paths);
        if added.is_empty() {
            return Ok(TrustAdapterResult {
                adapter: self.name().to_owned(),
                status: TrustStatus::AlreadyTrusted,
                paths_added: vec![],
            });
        }

        fs.write_file(&file, updated.as_bytes())?;
        Ok(TrustAdapterResult {
            adapter: self.name().to_owned(),
            status: TrustStatus::Updated,
            paths_added: added,
        })
    }
}

fn toml_escape(value: &str) -> String {
    value.replace('\\', "\\\\").replace('"', "\\\"")
}

fn codex_section_header(path: &Path) -> String {
    format!("[projects.\"{}\"]", toml_escape(&path.to_string_lossy()))
}

fn codex_toml_is_trusted(text: &str, path: &Path) -> bool {
    let header = codex_section_header(path);
    let mut in_section = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_section = trimmed == header;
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
        if content.lines().any(|line| line.trim() == header) {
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
                    in_section = trimmed == header;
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
