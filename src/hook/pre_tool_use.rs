//! Agent `PreToolUse` hook: allow file tools targeting the active
//! workspace's linked worktree directory — bidirectionally between configured
//! `repos_root` and `workspaces_root` when set, and neutrally for sibling
//! `<repo>.worktrees/` directories otherwise.
//!
//! Supports both Antigravity CLI (`antigravity_protojson`) and Claude Code
//! (`claude_hook_specific`) wire envelopes aligned to `agent-harness-specs`.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

use serde_json::Value;

use crate::hook::envelope::{EnvelopeStyle, encode_pre_tool_use_allow, parse_pre_tool_use};
use crate::system::{System, is_inside};

/// Antigravity tools this hook evaluates. Every other tool passes through
/// untouched.
///
/// Includes both Antigravity CLI tool names (`write_file`, `edit_file`,
/// `read_file`) and Cortex step-type names (`write_to_file`,
/// `replace_file_content`, `multi_replace_file_content`, `view_file`).
pub const FILE_TOOLS: [&str; 7] = [
    "write_file",
    "edit_file",
    "read_file",
    "write_to_file",
    "replace_file_content",
    "multi_replace_file_content",
    "view_file",
];

/// Claude Code file tools evaluated when a `claude_hook_specific` payload arrives.
pub const CLAUDE_FILE_TOOLS: [&str; 3] = ["Read", "Write", "Edit"];

/// Argument keys that carry the target file path across Antigravity file tools.
const ANTIGRAVITY_PATH_ARG_KEYS: [&str; 4] = ["Path", "path", "TargetFile", "AbsolutePath"];

/// Argument keys that carry the target file path across Claude Code file tools.
const CLAUDE_PATH_ARG_KEYS: [&str; 1] = ["file_path"];

/// The sibling directory suffix holding linked worktrees for `<repo>`.
const WORKTREES_SUFFIX: &str = ".worktrees";

/// Output emitted on stdout when an Antigravity tool call is allowed.
pub const ALLOW_JSON: &str = "{\"decision\":\"allow\"}\n";

/// Result of evaluating a `PreToolUse` payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    Allow,
    PassThrough,
}

/// Evaluation verdict carrying the matched wire-envelope style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Verdict {
    pub decision: Decision,
    pub style: EnvelopeStyle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Request {
    style: EnvelopeStyle,
    workspaces: Vec<PathBuf>,
    cwd: Option<PathBuf>,
    target: PathBuf,
}

fn parse_request(input: &[u8]) -> Option<Request> {
    let payload = parse_pre_tool_use(input)?;
    let (allowed_tools, path_keys): (&[&str], &[&str]) = match payload.style {
        EnvelopeStyle::AntigravityProtoJson => (&FILE_TOOLS, &ANTIGRAVITY_PATH_ARG_KEYS),
        EnvelopeStyle::ClaudeHookSpecific => (&CLAUDE_FILE_TOOLS, &CLAUDE_PATH_ARG_KEYS),
    };
    if !allowed_tools.contains(&payload.tool_name.as_str()) {
        return None;
    }

    let raw_path = path_keys.iter().find_map(|key| {
        payload
            .tool_args
            .get(*key)
            .and_then(Value::as_str)
            .filter(|path| !path.is_empty())
    })?;

    let workspaces = if payload.workspace_paths.is_empty() {
        payload.cwd.clone().into_iter().collect()
    } else {
        payload.workspace_paths
    };

    if workspaces.is_empty() {
        return None;
    }

    Some(Request {
        style: payload.style,
        workspaces,
        cwd: payload.cwd,
        target: PathBuf::from(raw_path),
    })
}

fn is_worktrees_dir(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.len() > WORKTREES_SUFFIX.len() && name.ends_with(WORKTREES_SUFFIX))
}

fn has_vcs_marker(system: &impl System, dir: &Path) -> bool {
    system.metadata(&dir.join(".git")).ok().flatten().is_some()
        || system.metadata(&dir.join(".jj")).ok().flatten().is_some()
}

/// Finds the nearest ancestor of `path` (strictly inside `root`) that contains
/// a `.git` or `.jj` marker.
fn find_vcs_root_inside(system: &impl System, path: &Path, root: &Path) -> Option<PathBuf> {
    for ancestor in path.ancestors() {
        if ancestor == root || !ancestor.starts_with(root) {
            break;
        }
        if has_vcs_marker(system, ancestor) {
            return Some(ancestor.to_path_buf());
        }
    }
    None
}

/// Pure fallback for deriving unified allowed roots when `.git`/`.jj` markers
/// are not present on disk (e.g. unit tests with `Fake`). Supports multi-segment
/// namespaces and bidirectional access (`repos` <-> `workspaces`).
fn unified_roots_pure(workspace: &Path, repos_root: &Path, workspaces_root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Ok(rel) = workspace.strip_prefix(repos_root) {
        let count = rel
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .count();
        if count >= 3 {
            out.push(workspaces_root.join(rel));
        }
    } else if let Ok(rel) = workspace.strip_prefix(workspaces_root) {
        let comps: Vec<Component<'_>> = rel
            .components()
            .filter(|c| matches!(c, Component::Normal(_)))
            .collect();
        // Need at least `<fqdn>/<namespace>/<repo>/<ws>` (4 segments).
        if comps.len() >= 4 {
            let repo_rel: PathBuf = comps[..comps.len() - 1].iter().collect();
            out.push(workspaces_root.join(&repo_rel));
            out.push(repos_root.join(&repo_rel));
        }
    }
    out
}

/// Derives allowed roots for `workspace` using `.git`/`.jj` boundary discovery
/// under `(repos_root, workspaces_root)`, falling back to path-component
/// matching when VCS markers are absent.
fn unified_roots_with_system(
    system: &impl System,
    workspace: &Path,
    repos_root: &Path,
    workspaces_root: &Path,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    if workspace.starts_with(repos_root) {
        if let Some(repo_root) = find_vcs_root_inside(system, workspace, repos_root)
            && let Ok(rel) = repo_root.strip_prefix(repos_root)
            && !rel.as_os_str().is_empty()
        {
            out.push(workspaces_root.join(rel));
            return out;
        }
    } else if workspace.starts_with(workspaces_root)
        && let Some(ws_dir) = find_vcs_root_inside(system, workspace, workspaces_root)
        && let Some(ws_container) = ws_dir.parent()
        && ws_container != workspaces_root
        && ws_container.starts_with(workspaces_root)
        && let Ok(repo_rel) = ws_container.strip_prefix(workspaces_root)
        && !repo_rel.as_os_str().is_empty()
    {
        out.push(ws_container.to_path_buf());
        out.push(repos_root.join(repo_rel));
        return out;
    }
    unified_roots_pure(workspace, repos_root, workspaces_root)
}

/// Derive the allowed `<parent>/<repo>.worktrees` root directories for a
/// resolved workspace path (neutral fallback when `repos_root` /
/// `workspaces_root` are not configured, and kept during transition).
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

/// Derive the allowed roots for `workspace` given optional configured
/// `(repos_root, workspaces_root)` (pure path-based helper).
pub fn worktrees_roots_with_config(
    workspace: &Path,
    repos_root: Option<&Path>,
    workspaces_root: Option<&Path>,
) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let (Some(rr), Some(rw)) = (repos_root, workspaces_root) {
        for root in unified_roots_pure(workspace, rr, rw) {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    for root in worktrees_roots(workspace) {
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
    evaluate_with_roots(input, system, None, None)
}

/// Evaluate a `PreToolUse` stdin payload with optional explicit `--repos-root`
/// and `--workspaces-root` overrides.
pub fn evaluate_with_roots(
    input: &[u8],
    system: &impl System,
    explicit_repos_root: Option<&Path>,
    explicit_workspaces_root: Option<&Path>,
) -> Decision {
    evaluate_verdict_with_roots(input, system, explicit_repos_root, explicit_workspaces_root)
        .map_or(Decision::PassThrough, |verdict| verdict.decision)
}

/// Evaluate a `PreToolUse` stdin payload and return the serialized canonical
/// wire output for the detected harness when allowed, or `None` on
/// pass-through.
pub fn evaluate_envelope_with_roots(
    input: &[u8],
    system: &impl System,
    explicit_repos_root: Option<&Path>,
    explicit_workspaces_root: Option<&Path>,
) -> Option<String> {
    let verdict =
        evaluate_verdict_with_roots(input, system, explicit_repos_root, explicit_workspaces_root)?;
    match verdict.decision {
        Decision::Allow => encode_pre_tool_use_allow(verdict.style).ok(),
        Decision::PassThrough => None,
    }
}

/// Evaluate a `PreToolUse` stdin payload returning both the decision and the
/// detected harness wire-envelope style.
pub fn evaluate_verdict_with_roots(
    input: &[u8],
    system: &impl System,
    explicit_repos_root: Option<&Path>,
    explicit_workspaces_root: Option<&Path>,
) -> Option<Verdict> {
    let request = parse_request(input)?;

    let target_candidate = if request.target.is_relative() {
        match &request.cwd {
            Some(cwd) => cwd.join(&request.target),
            None => request.target.clone(),
        }
    } else {
        request.target.clone()
    };

    let Ok(resolved_target) = system.real_path(&target_candidate) else {
        return Some(Verdict {
            decision: Decision::PassThrough,
            style: request.style,
        });
    };

    let explicit_pair = match (explicit_repos_root, explicit_workspaces_root) {
        (Some(r), Some(w)) => {
            let rr = system.real_path(r).unwrap_or_else(|_| r.to_path_buf());
            let rw = system.real_path(w).unwrap_or_else(|_| w.to_path_buf());
            Some((rr, rw))
        }
        _ => None,
    };

    for workspace in &request.workspaces {
        let Ok(resolved_ws) = system.real_path(workspace) else {
            continue;
        };
        let mut candidate_roots = Vec::new();
        if let Some((rr, rw)) = &explicit_pair {
            candidate_roots.extend(unified_roots_with_system(system, &resolved_ws, rr, rw));
        }
        for root in worktrees_roots(&resolved_ws) {
            if !candidate_roots.contains(&root) {
                candidate_roots.push(root);
            }
        }
        for root in candidate_roots {
            let Ok(resolved_root) = system.real_path(&root) else {
                continue;
            };
            if is_target_inside_root(&resolved_target, &resolved_root) {
                return Some(Verdict {
                    decision: Decision::Allow,
                    style: request.style,
                });
            }
        }
    }

    Some(Verdict {
        decision: Decision::PassThrough,
        style: request.style,
    })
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

    #[test]
    fn test_evaluate_allows_new_files_and_cortex_step_tools() {
        let fake =
            crate::system::Fake::new("2026-12-13T09:00:00Z".parse().expect("valid timestamp"));

        let cases = [
            (
                "write_file in existing worktree dir",
                r#"{"workspacePaths":["/workspace/repo"],"cwd":"/workspace/repo","toolCall":{"name":"write_file","args":{"Path":"/workspace/repo.worktrees/feat-a/new.txt"}}}"#,
            ),
            (
                "write_file in nonexistent nested subdir",
                r#"{"workspacePaths":["/workspace/repo"],"cwd":"/workspace/repo","toolCall":{"name":"write_file","args":{"Path":"/workspace/repo.worktrees/feat-a/.agents/skills.yaml"}}}"#,
            ),
            (
                "write_to_file with TargetFile",
                r#"{"workspacePaths":["/workspace/repo"],"cwd":"/workspace/repo","toolCall":{"name":"write_to_file","args":{"TargetFile":"/workspace/repo.worktrees/feat-a/.agents/skills.yaml"}}}"#,
            ),
            (
                "replace_file_content with TargetFile",
                r#"{"workspacePaths":["/workspace/repo"],"cwd":"/workspace/repo","toolCall":{"name":"replace_file_content","args":{"TargetFile":"/workspace/repo.worktrees/feat-a/src/lib.rs"}}}"#,
            ),
            (
                "multi_replace_file_content with TargetFile",
                r#"{"workspacePaths":["/workspace/repo"],"cwd":"/workspace/repo","toolCall":{"name":"multi_replace_file_content","args":{"TargetFile":"/workspace/repo.worktrees/feat-a/src/lib.rs"}}}"#,
            ),
            (
                "view_file with AbsolutePath",
                r#"{"workspacePaths":["/workspace/repo"],"cwd":"/workspace/repo","toolCall":{"name":"view_file","args":{"AbsolutePath":"/workspace/repo.worktrees/feat-a/README.md"}}}"#,
            ),
        ];

        for (label, payload) in cases {
            assert_eq!(
                evaluate(payload.as_bytes(), &fake),
                Decision::Allow,
                "{label}"
            );
        }
    }

    #[test]
    fn test_evaluate_rejects_dotdot_escape_in_nonexistent_tail() {
        let fake =
            crate::system::Fake::new("2026-12-13T09:00:00Z".parse().expect("valid timestamp"));

        let payload = r#"{"workspacePaths":["/workspace/repo"],"cwd":"/workspace/repo","toolCall":{"name":"write_file","args":{"Path":"/workspace/repo.worktrees/feat-a/.agents/../../../other-repo/secret.txt"}}}"#;
        assert_eq!(evaluate(payload.as_bytes(), &fake), Decision::PassThrough);
    }

    #[test]
    fn test_worktrees_roots_with_configured_roots() {
        let repos_root = Path::new("/Users/foo/dev/repos");
        let ws_root = Path::new("/Users/foo/dev/workspaces");

        let roots = worktrees_roots_with_config(
            Path::new("/Users/foo/dev/repos/github.com/acme/app"),
            Some(repos_root),
            Some(ws_root),
        );
        assert!(roots.contains(&PathBuf::from(
            "/Users/foo/dev/workspaces/github.com/acme/app"
        )));
        // Legacy sibling `.worktrees` remains supported during transition.
        assert!(roots.contains(&PathBuf::from(
            "/Users/foo/dev/repos/github.com/acme/app.worktrees"
        )));

        // Multi-segment subgroup namespace works without fixed depth.
        let subgroup_roots = worktrees_roots_with_config(
            Path::new("/Users/foo/dev/repos/git.example.com/acme/infra/service"),
            Some(repos_root),
            Some(ws_root),
        );
        assert!(subgroup_roots.contains(&PathBuf::from(
            "/Users/foo/dev/workspaces/git.example.com/acme/infra/service"
        )));

        // Running inside a linked workspace allows sibling workspaces AND the
        // owning primary repo (bidirectional).
        let ws_roots = worktrees_roots_with_config(
            Path::new("/Users/foo/dev/workspaces/github.com/acme/app/feat-a"),
            Some(repos_root),
            Some(ws_root),
        );
        assert!(ws_roots.contains(&PathBuf::from(
            "/Users/foo/dev/workspaces/github.com/acme/app"
        )));
        assert!(ws_roots.contains(&PathBuf::from("/Users/foo/dev/repos/github.com/acme/app")));

        // Namespace-level path (missing repo segment) must NOT unlock all repos.
        let shallow = worktrees_roots_with_config(
            Path::new("/Users/foo/dev/repos/github.com/acme"),
            Some(repos_root),
            Some(ws_root),
        );
        assert!(!shallow.contains(&PathBuf::from("/Users/foo/dev/workspaces/github.com/acme")));

        // Unconfigured: neutral fallback does NOT assume any hardcoded directory layout.
        let neutral = worktrees_roots(Path::new("/Users/foo/dev/repos/github.com/acme/app"));
        assert!(!neutral.contains(&PathBuf::from(
            "/Users/foo/dev/workspaces/github.com/acme/app"
        )));
    }

    #[test]
    fn test_evaluate_configured_workspaces_allow_and_deny() {
        let fake =
            crate::system::Fake::new("2026-12-15T12:00:00Z".parse().expect("valid timestamp"));
        let repos_root = Path::new("/home/u/dev/repos");
        let ws_root = Path::new("/home/u/dev/workspaces");

        let allow_cases = [
            (
                "file inside configured workspace from primary repo",
                r#"{"workspacePaths":["/home/u/dev/repos/github.com/acme/app"],"cwd":"/home/u/dev/repos/github.com/acme/app","toolCall":{"name":"edit_file","args":{"Path":"/home/u/dev/workspaces/github.com/acme/app/feat-a/src/lib.rs"}}}"#,
            ),
            (
                "new file inside configured workspace from sibling workspace",
                r#"{"workspacePaths":["/home/u/dev/workspaces/github.com/acme/app/feat-a"],"cwd":"/home/u/dev/workspaces/github.com/acme/app/feat-a","toolCall":{"name":"write_file","args":{"Path":"/home/u/dev/workspaces/github.com/acme/app/feat-b/new.rs"}}}"#,
            ),
            (
                "bidirectional: owning primary repo file from linked workspace",
                r#"{"workspacePaths":["/home/u/dev/workspaces/github.com/acme/app/feat-a"],"cwd":"/home/u/dev/workspaces/github.com/acme/app/feat-a","toolCall":{"name":"read_file","args":{"Path":"/home/u/dev/repos/github.com/acme/app/README.md"}}}"#,
            ),
            (
                "multi-segment subgroup workspace from primary repo",
                r#"{"workspacePaths":["/home/u/dev/repos/git.example.com/acme/infra/service"],"cwd":"/home/u/dev/repos/git.example.com/acme/infra/service","toolCall":{"name":"edit_file","args":{"Path":"/home/u/dev/workspaces/git.example.com/acme/infra/service/feat-a/main.tf"}}}"#,
            ),
            (
                "legacy sibling worktree still allowed during transition",
                r#"{"workspacePaths":["/home/u/dev/repos/github.com/acme/app"],"cwd":"/home/u/dev/repos/github.com/acme/app","toolCall":{"name":"read_file","args":{"path":"/home/u/dev/repos/github.com/acme/app.worktrees/old-wt/README.md"}}}"#,
            ),
        ];
        for (label, payload) in allow_cases {
            assert_eq!(
                evaluate_with_roots(payload.as_bytes(), &fake, Some(repos_root), Some(ws_root)),
                Decision::Allow,
                "{label}"
            );
        }

        let deny_cases = [
            (
                "other repo workspace",
                r#"{"workspacePaths":["/home/u/dev/repos/github.com/acme/app"],"cwd":"/home/u/dev/repos/github.com/acme/app","toolCall":{"name":"edit_file","args":{"Path":"/home/u/dev/workspaces/github.com/acme/other/feat-a/src/lib.rs"}}}"#,
            ),
            (
                "prefix collision on repo name",
                r#"{"workspacePaths":["/home/u/dev/repos/github.com/acme/app"],"cwd":"/home/u/dev/repos/github.com/acme/app","toolCall":{"name":"edit_file","args":{"Path":"/home/u/dev/workspaces/github.com/acme/app-evil/feat-a/src/lib.rs"}}}"#,
            ),
            (
                "workspaces container dir itself",
                r#"{"workspacePaths":["/home/u/dev/repos/github.com/acme/app"],"cwd":"/home/u/dev/repos/github.com/acme/app","toolCall":{"name":"write_file","args":{"Path":"/home/u/dev/workspaces/github.com/acme/app"}}}"#,
            ),
            (
                "dotdot escape to another repo workspace",
                r#"{"workspacePaths":["/home/u/dev/repos/github.com/acme/app"],"cwd":"/home/u/dev/repos/github.com/acme/app","toolCall":{"name":"write_file","args":{"Path":"/home/u/dev/workspaces/github.com/acme/app/feat-a/../../other/secret.txt"}}}"#,
            ),
        ];
        for (label, payload) in deny_cases {
            assert_eq!(
                evaluate_with_roots(payload.as_bytes(), &fake, Some(repos_root), Some(ws_root)),
                Decision::PassThrough,
                "{label}"
            );
        }
    }
}
