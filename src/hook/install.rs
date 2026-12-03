//! Pure planning for `hook install` and `hook uninstall`: resolving the hooks
//! folder, deciding what to do with each hook file, and locating the Nix
//! store path for the indirect garbage-collection root.

use std::path::{Component, Path, PathBuf};

use super::is_ours;
use crate::names::PROGRAM;

/// The indirect GC root's filename under `<common-dir>/<PROGRAM>/`.
pub const GC_ROOT_FILE: &str = "program";

/// Where the repository's indirect GC root symlink lives: inside the common
/// git directory under `<PROGRAM>/`, never under git's `worktrees/` folder.
pub fn gc_root_path(common_dir: &Path) -> PathBuf {
    common_dir.join(PROGRAM).join(GC_ROOT_FILE)
}

/// The `/nix/store/<hash>-<name>` store path holding `program`, or None when
/// `program` is not in `/nix/store`.
pub fn nix_store_path(program: &Path) -> Option<PathBuf> {
    let mut components = program.components();
    match (
        components.next(),
        components.next(),
        components.next(),
        components.next(),
    ) {
        (
            Some(Component::RootDir),
            Some(Component::Normal(nix)),
            Some(Component::Normal(store)),
            Some(Component::Normal(entry)),
        ) if nix == "nix" && store == "store" => Some(Path::new("/nix/store").join(entry)),
        _ => None,
    }
}

/// The repository's hooks folder, from `core.hooksPath` when configured, else
/// `<common_dir>/hooks`. A relative `core.hooksPath` is refused because it
/// breaks in linked worktrees.
pub fn resolve_hooks_dir(
    common_dir: &Path,
    configured: Option<&str>,
    home: Option<&Path>,
) -> Result<PathBuf, String> {
    let Some(raw) = configured.filter(|value| !value.is_empty()) else {
        return Ok(common_dir.join("hooks"));
    };
    if let Some(rest) = raw.strip_prefix("~/") {
        let home = home.ok_or_else(|| format!("core.hooksPath is {raw:?}, but HOME is unset"))?;
        return Ok(home.join(rest));
    }
    if raw == "~" {
        let home = home.ok_or_else(|| format!("core.hooksPath is {raw:?}, but HOME is unset"))?;
        return Ok(home.to_path_buf());
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        Ok(path.to_path_buf())
    } else {
        Err(format!(
            "core.hooksPath is relative ({raw:?}), which breaks in linked worktrees; set an absolute path or unset it"
        ))
    }
}

/// What is already at a hook's path before `install` or `uninstall` acts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Existing {
    Missing,
    File {
        bytes: Vec<u8>,
        executable: bool,
    },
    /// A directory, symlink or other non-regular entry.
    Other,
}

/// What `hook install` decides for one hook file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallAction {
    Install,
    Update,
    Unchanged,
    Refuse(String),
}

/// Decides what `hook install` should do for `path`, given the `desired` shim
/// text and what is currently there.
pub fn plan_install(path: &Path, desired: &str, existing: &Existing) -> InstallAction {
    match existing {
        Existing::Missing => InstallAction::Install,
        Existing::File { bytes, executable }
            if bytes.as_slice() == desired.as_bytes() && *executable =>
        {
            InstallAction::Unchanged
        }
        Existing::File { bytes, .. } if is_ours(bytes) => InstallAction::Update,
        Existing::File { .. } => InstallAction::Refuse(format!(
            "{} exists and is not a {PROGRAM} hook",
            path.display()
        )),
        Existing::Other => InstallAction::Refuse(format!(
            "{} exists and is not a regular file",
            path.display()
        )),
    }
}

/// What `hook uninstall` decides for one hook file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UninstallAction {
    Remove,
    Unchanged,
    SkipForeign,
}

/// Decides what `hook uninstall` should do for one hook file.
pub fn plan_uninstall(existing: &Existing) -> UninstallAction {
    match existing {
        Existing::Missing => UninstallAction::Unchanged,
        Existing::File { bytes, .. } if is_ours(bytes) => UninstallAction::Remove,
        Existing::File { .. } | Existing::Other => UninstallAction::SkipForeign,
    }
}

/// What `hook install` decides for the indirect Nix GC root.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GcRootAction {
    Register(PathBuf),
    Unchanged,
    Skip(String),
}

/// Decides whether to register `<common-dir>/<PROGRAM>/program` as an
/// indirect Nix GC root pointing at `program`'s store path.
pub fn plan_gc_root(
    program: &Path,
    has_nix_store: bool,
    existing_link: Option<&Path>,
) -> GcRootAction {
    let Some(store_path) = nix_store_path(program) else {
        return GcRootAction::Skip("program is not in /nix/store".to_owned());
    };
    if existing_link == Some(store_path.as_path()) {
        return GcRootAction::Unchanged;
    }
    if !has_nix_store {
        return GcRootAction::Skip("nix-store is not on PATH".to_owned());
    }
    GcRootAction::Register(store_path)
}
