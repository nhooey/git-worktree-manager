//! Integration tests for `git-worktree-manager hook pre-tool-use`.

use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::process::{Command, Stdio};

use git_worktree_manager::cli;
use git_worktree_manager::commands::Status;
use git_worktree_manager::hook::envelope::{EnvelopeStyle, encode_pre_tool_use_allow};
use git_worktree_manager::hook::pre_tool_use::ALLOW_JSON;
use git_worktree_manager::names::PROGRAM;
use git_worktree_manager::system::Fake;
use jiff::Timestamp;
use serde_json::{Value, json};

const BIN: &str = env!("CARGO_BIN_EXE_git-worktree-manager");

const ALLOW_WRITE_NEW_FILE: &str = include_str!("fixtures/pre_tool_use/allow-write-new-file.json");
const ALLOW_EDIT_FILE: &str = include_str!("fixtures/pre_tool_use/allow-edit-file.json");
const ALLOW_READ_FILE_LOWERCASE: &str =
    include_str!("fixtures/pre_tool_use/allow-read-file-lowercase-path.json");
const ALLOW_FROM_WORKTREE: &str =
    include_str!("fixtures/pre_tool_use/allow-from-worktree-workspace.json");
const ALLOW_CWD_FALLBACK: &str = include_str!("fixtures/pre_tool_use/allow-cwd-fallback.json");
const ALLOW_ANTIGRAVITY_CANONICAL: &str =
    include_str!("fixtures/pre_tool_use/allow-antigravity-canonical.json");
const ALLOW_CLAUDE_WRITE: &str = include_str!("fixtures/pre_tool_use/allow-claude-write.json");
const ALLOW_CLAUDE_READ: &str = include_str!("fixtures/pre_tool_use/allow-claude-read.json");
const ALLOW_CLAUDE_EDIT: &str = include_str!("fixtures/pre_tool_use/allow-claude-edit.json");
const DENY_OTHER_REPO: &str = include_str!("fixtures/pre_tool_use/deny-other-repo-worktree.json");
const DENY_PREFIX_COLLISION: &str =
    include_str!("fixtures/pre_tool_use/deny-prefix-collision.json");
const DENY_DOTDOT_TRAVERSAL: &str =
    include_str!("fixtures/pre_tool_use/deny-dotdot-traversal.json");
const DENY_NON_FILE_TOOL: &str = include_str!("fixtures/pre_tool_use/deny-non-file-tool.json");
const DENY_CLAUDE_NON_FILE_TOOL: &str =
    include_str!("fixtures/pre_tool_use/deny-claude-non-file-tool.json");
const DENY_ANTIGRAVITY_WRONG_EVENT: &str =
    include_str!("fixtures/pre_tool_use/deny-antigravity-wrong-event.json");
const DENY_CLAUDE_WRONG_EVENT: &str =
    include_str!("fixtures/pre_tool_use/deny-claude-wrong-event.json");
const DENY_MALFORMED: &str = include_str!("fixtures/pre_tool_use/deny-malformed.txt");
const DENY_WORKTREES_DIR_ITSELF: &str =
    include_str!("fixtures/pre_tool_use/deny-worktrees-dir-itself.json");
const TEMPLATE_SYMLINK: &str = include_str!("fixtures/pre_tool_use/template-symlink.json");

fn argv() -> Vec<OsString> {
    [PROGRAM, "hook", "pre-tool-use"]
        .into_iter()
        .map(OsString::from)
        .collect()
}

fn run_fake(input: &str) -> (Status, String, String) {
    let mut system = Fake::new(
        "2026-12-13T09:00:00Z"
            .parse::<Timestamp>()
            .expect("valid timestamp"),
    )
    .with_stdin(input);
    let status = cli::run(argv(), &mut system);
    (status, system.stdout, system.stderr)
}

fn run_binary(input: &str) -> (i32, String, String) {
    run_binary_with_args(&["hook", "pre-tool-use"], input)
}

fn run_binary_with_args(args: &[&str], input: &str) -> (i32, String, String) {
    let mut child = Command::new(BIN)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn binary");

    child
        .stdin
        .as_mut()
        .expect("piped stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");

    let output = child.wait_with_output().expect("wait for binary");
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

fn render_template(ws: &Path, target: &Path) -> String {
    TEMPLATE_SYMLINK
        .replace("__WS__", &ws.display().to_string())
        .replace("__TARGET__", &target.display().to_string())
}

#[test]
fn test_allows_matching_file_tools() {
    for (name, fixture) in [
        ("write_new_file", ALLOW_WRITE_NEW_FILE),
        ("edit_file", ALLOW_EDIT_FILE),
        ("read_file_lowercase_path", ALLOW_READ_FILE_LOWERCASE),
        ("from_worktree_workspace", ALLOW_FROM_WORKTREE),
        ("cwd_fallback", ALLOW_CWD_FALLBACK),
        ("antigravity_canonical", ALLOW_ANTIGRAVITY_CANONICAL),
    ] {
        let (status, stdout, stderr) = run_fake(fixture);
        assert_eq!(status, Status::Done, "{name}: exit status");
        assert_eq!(stdout, ALLOW_JSON, "{name}: stdout");
        assert_eq!(stderr, "", "{name}: stderr");
    }
}

#[test]
fn test_allows_claude_code_canonical_pre_tool_use_envelopes() {
    let expected =
        encode_pre_tool_use_allow(EnvelopeStyle::ClaudeHookSpecific).expect("claude allow json");
    for (name, fixture) in [
        ("claude_write", ALLOW_CLAUDE_WRITE),
        ("claude_read", ALLOW_CLAUDE_READ),
        ("claude_edit", ALLOW_CLAUDE_EDIT),
    ] {
        let (status, stdout, stderr) = run_fake(fixture);
        assert_eq!(status, Status::Done, "{name}: exit status");
        assert_eq!(stdout, expected, "{name}: stdout");
        assert_eq!(stderr, "", "{name}: stderr");
        let parsed: Value = serde_json::from_str(&stdout).expect("valid JSON");
        assert_eq!(
            parsed,
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "allow",
                }
            }),
            "{name}: canonical claude_hook_specific wire schema"
        );
    }
}

#[test]
fn test_passes_through_denied_and_invalid_payloads() {
    for (name, fixture) in [
        ("other_repo_worktree", DENY_OTHER_REPO),
        ("prefix_collision", DENY_PREFIX_COLLISION),
        ("dotdot_traversal", DENY_DOTDOT_TRAVERSAL),
        ("non_file_tool", DENY_NON_FILE_TOOL),
        ("claude_non_file_tool", DENY_CLAUDE_NON_FILE_TOOL),
        ("antigravity_wrong_event", DENY_ANTIGRAVITY_WRONG_EVENT),
        ("claude_wrong_event", DENY_CLAUDE_WRONG_EVENT),
        ("malformed", DENY_MALFORMED),
        ("worktrees_dir_itself", DENY_WORKTREES_DIR_ITSELF),
    ] {
        let (status, stdout, stderr) = run_fake(fixture);
        assert_eq!(status, Status::Done, "{name}: exit status");
        assert_eq!(stdout, "", "{name}: stdout");
        assert_eq!(stderr, "", "{name}: stderr");
    }
}

#[test]
fn test_binary_allows_nonexistent_nested_file_across_symlinked_prefix() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let real_parent = tmp.path().join("private/git");
    let link_parent = tmp.path().join("git");
    fs::create_dir_all(real_parent.join("repo")).expect("create repo dir");
    fs::create_dir_all(real_parent.join("repo.worktrees/feat-new")).expect("create worktree dir");
    symlink(&real_parent, &link_parent).expect("create symlinked parent");

    // Workspace via symlink, target via real path (non-existent `.agents/skills.yaml`).
    let payload_a = render_template(
        &link_parent.join("repo"),
        &real_parent.join("repo.worktrees/feat-new/.agents/skills.yaml"),
    );
    let (code, stdout, stderr) = run_binary(&payload_a);
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert_eq!(stdout, ALLOW_JSON);

    // Workspace via real path, target via symlink (non-existent branch and file).
    let payload_b = render_template(
        &real_parent.join("repo"),
        &link_parent.join("repo.worktrees/brand-new-branch/.agents/skills.yaml"),
    );
    let (code, stdout, stderr) = run_binary(&payload_b);
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert_eq!(stdout, ALLOW_JSON);
}

#[test]
fn test_binary_rejects_symlink_escape_and_dotdot_traversal() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let repo = root.join("repo");
    let wt_branch = root.join("repo.worktrees/feat-escape");
    let outside = root.join("other-repo");
    fs::create_dir_all(&repo).expect("create repo");
    fs::create_dir_all(&wt_branch).expect("create worktree branch");
    fs::create_dir_all(&outside).expect("create other-repo");

    // Symlink inside the worktree pointing outside `.worktrees/`.
    let escape_link = wt_branch.join("escape");
    symlink(&outside, &escape_link).expect("create escape symlink");

    let payload_escape = render_template(&repo, &escape_link.join("secret.txt"));
    let (code, stdout, stderr) = run_binary(&payload_escape);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (0, "", ""));

    // Dangling symlink inside the worktree pointing outside `.worktrees/`.
    let dangling_link = wt_branch.join("dangling");
    symlink(outside.join("nonexistent-dir"), &dangling_link).expect("create dangling symlink");

    let payload_dangling = render_template(&repo, &dangling_link.join("new.txt"));
    let (code, stdout, stderr) = run_binary(&payload_dangling);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (0, "", ""));

    // `..` traversal escaping `.worktrees/` into `other-repo`.
    let payload_dotdot = render_template(&repo, &wt_branch.join("../../other-repo/file.txt"));
    let (code, stdout, stderr) = run_binary(&payload_dotdot);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (0, "", ""));

    // Malformed JSON through the real binary exits 0 with empty stdout/stderr.
    let (code, stdout, stderr) = run_binary(DENY_MALFORMED);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (0, "", ""));
}

#[test]
fn test_binary_allows_configured_workspaces_bidirectionally_and_rejects_escapes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let root = tmp.path();
    let repos_root = root.join("dev/repos");
    let ws_root = root.join("dev/workspaces");
    let repo = repos_root.join("git.example.com/acme/infra/app");
    let ws = ws_root.join("git.example.com/acme/infra/app/feat-a");
    let other_ws = ws_root.join("git.example.com/acme/infra/other/feat-a");
    fs::create_dir_all(repo.join(".git")).expect("create repo .git");
    fs::create_dir_all(&ws).expect("create workspace");
    fs::write(ws.join(".git"), "gitdir: ../../.git/worktrees/feat-a\n").expect("ws .git");
    fs::create_dir_all(&other_ws).expect("create other workspace");

    let repos_str = repos_root.to_string_lossy().into_owned();
    let ws_str = ws_root.to_string_lossy().into_owned();
    let hook_args = [
        "hook",
        "pre-tool-use",
        "--repos-root",
        &repos_str,
        "--workspaces-root",
        &ws_str,
    ];

    // Allow file inside `<workspaces_root>/<fqdn>/<multi-seg-ns>/<repo>/<ws>/...`
    let allow_payload = render_template(&repo, &ws.join("src/new_file.rs"));
    let (code, stdout, stderr) = run_binary_with_args(&hook_args, &allow_payload);
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert_eq!(stdout, ALLOW_JSON);

    // Without configured roots, neutral fallback does NOT allow external workspace.
    let (code, stdout, stderr) = run_binary(&allow_payload);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (0, "", ""));

    // Bidirectional: allow reading owning primary repo from inside linked workspace.
    let allow_bidir = render_template(&ws, &repo.join("README.md"));
    let (code, stdout, stderr) = run_binary_with_args(&hook_args, &allow_bidir);
    assert_eq!((code, stderr.as_str()), (0, ""));
    assert_eq!(stdout, ALLOW_JSON);

    // Deny file inside another repo's workspace.
    let deny_other = render_template(&repo, &other_ws.join("secret.txt"));
    let (code, stdout, stderr) = run_binary_with_args(&hook_args, &deny_other);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (0, "", ""));

    // Deny `..` traversal escaping into another repo's workspace.
    let deny_dotdot = render_template(&repo, &ws.join("../../other/feat-a/secret.txt"));
    let (code, stdout, stderr) = run_binary_with_args(&hook_args, &deny_dotdot);
    assert_eq!((code, stdout.as_str(), stderr.as_str()), (0, "", ""));
}
