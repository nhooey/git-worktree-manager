//! Antigravity `PreToolUse` hook: allow file tools targeting the active
//! workspace's sibling `<repo>.worktrees/` directory.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::Value;

use crate::system::{System, is_inside};

/// Tools this hook evaluates. Every other tool passes through untouched.
const FILE_TOOLS: [&str; 3] = ["write_file", "edit_file", "read_file"];

/// The sibling directory suffix holding linked worktrees for `<repo>`.
const WORKTREES_SUFFIX: &str = ".worktrees";

/// Output emitted on stdout when a tool call is allowed.
pub const ALLOW_JSON: &str = "{\"decision\":\"allow\"}\n";

/// Result of evaluating a `PreToolUse` payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    PassThrough,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct Payload {
    #[serde(default, rename = "workspacePaths")]
    workspace_paths: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default, rename = "toolCall")]
    tool_call: Option<ToolCall>,
}

#[derive(Clone, Debug, Deserialize)]
struct ToolCall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    args: Value,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Request {
    workspaces: Vec<PathBuf>,
    cwd: Option<PathBuf>,
    target: PathBuf,
}

fn parse_request(input: &[u8]) -> Option<Request> {
    let payload: Payload = serde_json::from_slice(input).ok()?;
    let tool_call = payload.tool_call?;
    if !FILE_TOOLS.contains(&tool_call.name.as_str()) {
        return None;
    }

    let raw_path = tool_call
        .args
        .get("Path")
        .or_else(|| tool_call.args.get("path"))
        .and_then(Value::as_str)
        .filter(|path| !path.is_empty())?;

    let cwd = payload.cwd.filter(|dir| !dir.is_empty()).map(PathBuf::from);

    let workspaces: Vec<PathBuf> = payload
        .workspace_paths
        .into_iter()
        .filter(|ws| !ws.is_empty())
        .map(PathBuf::from)
        .collect();

    let workspaces = if workspaces.is_empty() {
        cwd.clone().into_iter().collect()
    } else {
        workspaces
    };

    if workspaces.is_empty() {
        return None;
    }

    Some(Request {
        workspaces,
        cwd,
        target: PathBuf::from(raw_path),
    })
}

fn is_worktrees_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.len() > WORKTREES_SUFFIX.len() && name.ends_with(WORKTREES_SUFFIX))
}

/// Derive the allowed `<parent>/<repo>.worktrees` root directories for a
/// resolved workspace path.
///
/// For a normal checkout `<parent>/<repo>`, this yields
/// `<parent>/<repo>.worktrees`. If `workspace` is itself inside a
/// `<parent>/<repo>.worktrees/<branch>` directory (or deeper), this also yields
/// the owning `<parent>/<repo>.worktrees` directory so sibling worktrees are
/// allowed.
pub fn worktrees_roots(workspace: &Path) -> Vec<PathBuf> {
    let mut roots = Vec::new();

    for ancestor in workspace.ancestors() {
        if is_worktrees_dir(ancestor) {
            let root = ancestor.to_path_buf();
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }

    if !is_worktrees_dir(workspace)
        && let (Some(parent), Some(name)) = (workspace.parent(), workspace.file_name())
    {
        let mut sibling = OsString::from(name);
        sibling.push(WORKTREES_SUFFIX);
        let root = parent.join(sibling);
        if !roots.contains(&root) {
            roots.push(root);
        }
    }

    roots
}

/// Whether `resolved_target` is strictly inside `resolved_root`, component by
/// component.
pub fn is_target_inside_root(resolved_target: &Path, resolved_root: &Path) -> bool {
    resolved_target != resolved_root && is_inside(resolved_target, resolved_root)
}

/// Evaluate a `PreToolUse` stdin payload against `system`.
///
/// Fails open (`Decision::PassThrough`) on malformed input, unsupported tools,
/// missing paths, or any path resolution failure.
pub fn evaluate(input: &[u8], system: &impl System) -> Decision {
    let Some(request) = parse_request(input) else {
        return Decision::PassThrough;
    };

    let target_candidate = if request.target.is_relative() {
        match &request.cwd {
            Some(cwd) => cwd.join(&request.target),
            None => request.target.clone(),
        }
    } else {
        request.target.clone()
    };

    let Ok(resolved_target) = system.real_path(&target_candidate) else {
        return Decision::PassThrough;
    };

    for workspace in &request.workspaces {
        let Ok(resolved_ws) = system.real_path(workspace) else {
            continue;
        };
        for root in worktrees_roots(&resolved_ws) {
            let Ok(resolved_root) = system.real_path(&root) else {
                continue;
            };
            if is_target_inside_root(&resolved_target, &resolved_root) {
                return Decision::Allow;
            }
        }
    }

    Decision::PassThrough
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_worktrees_roots_for_main_checkout() {
        let roots = worktrees_roots(Path::new("/Users/foo/git/git-marshal"));
        assert_eq!(
            roots,
            vec![PathBuf::from("/Users/foo/git/git-marshal.worktrees")]
        );
    }

    #[test]
    fn test_worktrees_roots_for_linked_worktree() {
        let roots = worktrees_roots(Path::new("/Users/foo/git/git-marshal.worktrees/feat-a"));
        assert!(roots.contains(&PathBuf::from("/Users/foo/git/git-marshal.worktrees")));
    }

    #[test]
    fn test_worktrees_roots_for_nested_dir_in_worktree() {
        let roots = worktrees_roots(Path::new(
            "/Users/foo/git/git-marshal.worktrees/feat-a/crates/core",
        ));
        assert!(roots.contains(&PathBuf::from("/Users/foo/git/git-marshal.worktrees")));
    }

    #[test]
    fn test_worktrees_roots_ignores_bare_dot_worktrees() {
        let roots = worktrees_roots(Path::new("/Users/foo/git/.worktrees/feat-a"));
        assert!(!roots.contains(&PathBuf::from("/Users/foo/git/.worktrees")));
    }

    #[test]
    fn test_is_target_inside_root_component_wise() {
        let root = Path::new("/Users/foo/git/git-marshal.worktrees");
        assert!(is_target_inside_root(
            Path::new("/Users/foo/git/git-marshal.worktrees/feat-a/file.rs"),
            root,
        ));
        assert!(!is_target_inside_root(root, root));
        assert!(!is_target_inside_root(
            Path::new("/Users/foo/git/git-marshal.worktrees-evil/feat-a/file.rs"),
            root,
        ));
    }
}
