//! Integration tests for the bundled Claude Code (`plugins/claude/`) and
//! Antigravity CLI (`plugins/antigravity/`) plugins and the Rust agent-hook
//! subcommands (`hook session-start`, `hook subagent-stop`, `hook pre-tool-use`).

mod sandbox;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use git_worktree_manager::hook::pre_tool_use::{ALLOW_JSON, FILE_TOOLS};
use git_worktree_manager::model::ids::{
    AttentionCode, CommandName, OutcomeKind, RuleId, WorktreeAction,
};
use git_worktree_manager::model::report::{Report, RepositoryReport, SCHEMA, WorktreeReport};
use git_worktree_manager::model::{Note, Oid};
use git_worktree_manager::names::{self, EVENTS_FILE, LAST_SWEEP_FILE};
use sandbox::{Sandbox, exists, join, real};
use serde_json::{Value, json};

const SESSION_START_CLAUDE: &str = include_str!("fixtures/session_start/template-claude.json");
const SESSION_START_ANTIGRAVITY: &str =
    include_str!("fixtures/session_start/template-antigravity.json");
const SESSION_START_CODEX: &str = include_str!("fixtures/session_start/template-codex.json");
const SESSION_START_WRONG_EVENT: &str =
    include_str!("fixtures/session_start/template-wrong-event.json");
const SESSION_START_MALFORMED: &str = include_str!("fixtures/session_start/malformed.txt");

const SUBAGENT_STOP_CLAUDE: &str = include_str!("fixtures/subagent_stop/template-claude.json");
const SUBAGENT_STOP_TRAVERSAL: &str =
    include_str!("fixtures/subagent_stop/template-traversal.json");
const SUBAGENT_STOP_MISSING_AGENT: &str =
    include_str!("fixtures/subagent_stop/template-missing-agent.json");
const SUBAGENT_STOP_WRONG_EVENT: &str =
    include_str!("fixtures/subagent_stop/template-wrong-event.json");
const SUBAGENT_STOP_MALFORMED: &str = include_str!("fixtures/subagent_stop/malformed.txt");
const DENY_NON_FILE_TOOL: &str = include_str!("fixtures/pre_tool_use/deny-non-file-tool.json");

fn manifest_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn collect_relative_files(root: &Path) -> Vec<String> {
    fn walk(base: &Path, current: &Path, out: &mut Vec<String>) {
        let mut entries: Vec<_> = fs::read_dir(current)
            .expect("read_dir")
            .map(|entry| entry.expect("entry"))
            .collect();
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).expect("symlink_metadata");
            assert!(
                !meta.file_type().is_symlink(),
                "plugin directory must not contain symlinks: {}",
                path.display()
            );
            if meta.is_dir() {
                walk(base, &path, out);
            } else {
                let rel = path
                    .strip_prefix(base)
                    .expect("strip_prefix")
                    .to_string_lossy()
                    .into_owned();
                out.push(rel);
            }
        }
    }
    let mut files = Vec::new();
    walk(root, root, &mut files);
    files
}

fn read_json(path: &Path) -> Value {
    let raw = fs::read_to_string(path).unwrap_or_else(|err| panic!("{}: {err}", path.display()));
    serde_json::from_str(&raw).unwrap_or_else(|err| panic!("{}: {err}", path.display()))
}

fn common_dir(s: &Sandbox, repo: &str) -> PathBuf {
    let out = s.git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    PathBuf::from(real(out.trim()))
}

fn state_dir(s: &Sandbox, repo: &str) -> PathBuf {
    names::state_dir(&s.environment(), &common_dir(s, repo)).expect("state dir")
}

fn hooks_log_path(s: &Sandbox) -> PathBuf {
    names::hooks_log_file(&s.environment()).expect("hooks log path")
}

fn stamp_path(s: &Sandbox, repo: &str) -> PathBuf {
    names::session_notice_stamp(&s.environment(), &common_dir(s, repo)).expect("stamp path")
}

fn write_last_sweep_report(s: &Sandbox, repo: &str, locked_landed_count: usize) {
    let common = common_dir(s, repo);
    let oid = Oid::from_hex(&"a".repeat(40)).expect("oid");
    let worktrees = (0..locked_landed_count)
        .map(|index| WorktreeReport {
            path: PathBuf::from(format!("{repo}.worktrees/wt-{index}")),
            branch: Some(format!("wt-{index}")),
            head: Some(oid),
            main: false,
            action: WorktreeAction::Keep,
            rule: RuleId::WorktreeKeep,
            outcome: OutcomeKind::None,
            error: None,
            archive: None,
            tests: Vec::new(),
            reasons: Vec::new(),
            survives: Vec::new(),
            lock: None,
            attention: vec![Note::new(AttentionCode::LockedLanded, "locked 2d")],
            bytes: None,
        })
        .collect();
    let report = Report {
        schema: SCHEMA,
        command: CommandName::Sweep,
        dry_run: true,
        time: "2026-12-13T09:00:00Z".parse().expect("ts"),
        repositories: vec![RepositoryReport {
            path: PathBuf::from(repo),
            common_dir: Some(common),
            default: None,
            problem: None,
            worktrees,
            branches: Vec::new(),
            backup: None,
            rescues: Vec::new(),
            build_output: Vec::new(),
            totals: BTreeMap::new(),
        }],
        totals: BTreeMap::new(),
        backup_note: None,
    };
    let path = state_dir(s, repo).join(LAST_SWEEP_FILE);
    s.write(
        &path.to_string_lossy(),
        &serde_json::to_string_pretty(&report).expect("serialize report"),
    );
}

fn render_cwd(template: &str, cwd: &str) -> String {
    template.replace("__CWD__", cwd)
}

fn render_subagent(template: &str, cwd: &str, agent: &str) -> String {
    template.replace("__CWD__", cwd).replace("__AGENT__", agent)
}

fn add_claude_agent_worktree(s: &Sandbox, repo: &str, agent_id: &str) -> String {
    let wt = join(repo, &format!(".claude/worktrees/agent-{agent_id}"));
    fs::create_dir_all(Path::new(&wt).parent().expect("parent")).expect("mkdir .claude/worktrees");
    s.git(
        repo,
        &[
            "worktree",
            "add",
            "--quiet",
            "-b",
            &format!("agent-{agent_id}"),
            &wt,
        ],
    );
    real(&wt)
}

fn lock_worktree(s: &Sandbox, repo: &str, wt: &str, reason: &str) {
    s.git(repo, &["worktree", "lock", "--reason", reason, wt]);
}

fn is_worktree_locked(s: &Sandbox, repo: &str, wt: &str) -> bool {
    let target = real(wt);
    let porcelain = s.git(repo, &["worktree", "list", "--porcelain"]);
    let mut current: Option<String> = None;
    for line in porcelain.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            current = Some(real(path));
        } else if line.is_empty() {
            current = None;
        } else if current.as_deref() == Some(target.as_str())
            && (line == "locked" || line.starts_with("locked "))
        {
            return true;
        }
    }
    false
}

fn read_events(s: &Sandbox, repo: &str) -> Vec<Value> {
    let path = state_dir(s, repo).join(EVENTS_FILE);
    if !path.exists() {
        return Vec::new();
    }
    sandbox::read(&path.to_string_lossy())
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("JSON event"))
        .collect()
}

// Plugin manifests, hooks.json, and layout ------------------------------------

#[test]
fn test_claude_plugin_manifest_hooks_and_layout() {
    let plugin_root = manifest_dir().join("plugins/claude");
    let files = collect_relative_files(&plugin_root);
    assert_eq!(
        files,
        vec![".claude-plugin/plugin.json", "hooks/hooks.json"]
    );
    assert!(
        !plugin_root.join("scripts").exists(),
        "Bash hook scripts must be removed"
    );

    let manifest = read_json(&plugin_root.join(".claude-plugin/plugin.json"));
    assert_eq!(manifest["name"], "git-worktree-manager-hooks");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));
    assert!(
        manifest["description"]
            .as_str()
            .is_some_and(|text| !text.is_empty())
    );

    let hooks_doc = read_json(&plugin_root.join("hooks/hooks.json"));
    let hooks_obj = hooks_doc["hooks"]
        .as_object()
        .expect("hooks object in hooks/hooks.json");
    let mut keys: Vec<&str> = hooks_obj.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, vec!["SessionStart", "SubagentStop"]);

    let session_start_hook = &hooks_obj["SessionStart"][0]["hooks"][0];
    assert_eq!(session_start_hook["type"], "command");
    assert_eq!(
        session_start_hook["command"],
        "@gitWorktreeManager@/bin/git-worktree-manager hook session-start"
    );

    let subagent_stop_hook = &hooks_obj["SubagentStop"][0]["hooks"][0];
    assert_eq!(subagent_stop_hook["type"], "command");
    assert_eq!(
        subagent_stop_hook["command"],
        "@gitWorktreeManager@/bin/git-worktree-manager hook subagent-stop"
    );
    assert_eq!(subagent_stop_hook["async"], true);
    assert_eq!(subagent_stop_hook["timeout"], 30);

    // Smoke-verify the wired subcommand arguments directly against the binary.
    let s = Sandbox::new();
    for command_template in [
        session_start_hook["command"].as_str().expect("cmd"),
        subagent_stop_hook["command"].as_str().expect("cmd"),
    ] {
        let sub_args: Vec<&str> = command_template
            .strip_prefix("@gitWorktreeManager@/bin/git-worktree-manager ")
            .expect("pinned binary prefix")
            .split_whitespace()
            .collect();
        let ran = s.run_with_input(&sub_args, None, &[], b"");
        assert_eq!(
            (ran.code, ran.stdout.as_str(), ran.stderr.as_str()),
            (0, "", ""),
            "wired command: {sub_args:?}"
        );
    }
}

#[test]
fn test_antigravity_plugin_manifest_hooks_and_layout() {
    let plugin_root = manifest_dir().join("plugins/antigravity");
    let files = collect_relative_files(&plugin_root);
    assert_eq!(files, vec!["hooks.json", "plugin.json"]);

    let manifest = read_json(&plugin_root.join("plugin.json"));
    assert_eq!(manifest["name"], "git-worktree-manager");
    assert_eq!(manifest["version"], env!("CARGO_PKG_VERSION"));

    let hooks_doc = read_json(&plugin_root.join("hooks.json"));
    let root_obj = hooks_doc.as_object().expect("hooks.json root object");
    assert!(
        !root_obj.contains_key("hooks"),
        "Antigravity plugin hooks.json uses plugin-scoped group keys, not top-level `hooks`"
    );

    let pre_tool = &hooks_doc["git-worktree-manager"]["PreToolUse"][0];
    assert_eq!(pre_tool["matcher"], FILE_TOOLS.join("|"));

    let handler = &pre_tool["hooks"][0];
    assert_eq!(handler["type"], "command");
    assert_eq!(
        handler["command"],
        "@gitWorktreeManager@/bin/git-worktree-manager hook pre-tool-use"
    );
    assert_eq!(handler["timeout"], 5);

    // Smoke-verify the wired command passes through non-file tool calls and allows matching file tools.
    let sub_args: Vec<&str> = handler["command"]
        .as_str()
        .expect("cmd")
        .strip_prefix("@gitWorktreeManager@/bin/git-worktree-manager ")
        .expect("pinned binary prefix")
        .split_whitespace()
        .collect();
    let s = Sandbox::new();
    let deny = s.run_with_input(&sub_args, None, &[], DENY_NON_FILE_TOOL.as_bytes());
    assert_eq!(
        (deny.code, deny.stdout.as_str(), deny.stderr.as_str()),
        (0, "", "")
    );

    let repo = s.repo(&[]);
    let wt = s.add_worktree(&repo, "smoke-allow");
    let allow_payload = json!({
        "conversationId": "conv-smoke",
        "workspacePaths": [repo],
        "hookEventName": "PreToolUse",
        "cwd": repo,
        "toolCall": {
            "id": "call-smoke",
            "name": "write_file",
            "args": {
                "Path": join(&wt, "new.txt"),
                "Content": "ok\n",
            }
        }
    });
    let allow = s.run_with_input(&sub_args, None, &[], allow_payload.to_string().as_bytes());
    assert_eq!((allow.code, allow.stderr.as_str()), (0, ""));
    assert_eq!(allow.stdout, ALLOW_JSON);
}

// SubagentStop ----------------------------------------------------------------

#[test]
fn test_subagent_stop_releases_claude_agent_lock_and_logs_event() {
    let s = Sandbox::new();
    let repo = s.repo(&[]);
    let agent = "abc123";
    let agent_wt = add_claude_agent_worktree(&s, &repo, agent);
    let reason = "claude agent agent-abc123 (pid 99999 start 2026-12-13T09:00:00Z)";
    lock_worktree(&s, &repo, &agent_wt, reason);
    assert!(is_worktree_locked(&s, &repo, &agent_wt));

    let payload = render_subagent(SUBAGENT_STOP_CLAUDE, &repo, agent);
    let ran = s.run_with_input(&["hook", "subagent-stop"], None, &[], payload.as_bytes());
    assert_eq!(
        (ran.code, ran.stdout.as_str(), ran.stderr.as_str()),
        (0, "", "")
    );
    assert!(!is_worktree_locked(&s, &repo, &agent_wt));
    assert!(!hooks_log_path(&s).exists());

    let events = read_events(&s, &repo);
    assert!(
        events.iter().any(|event| {
            event["event"] == "lock-release"
                && event["worktree"] == agent_wt
                && event["previous_reason"] == reason
                && event["by"] == "SubagentStop"
        }),
        "{events:#?}"
    );
}

#[test]
fn test_subagent_stop_matches_from_agent_worktree_and_sibling_worktree() {
    let s = Sandbox::new();
    let repo = s.repo(&[]);
    let agent = "abc123";
    let agent_wt = add_claude_agent_worktree(&s, &repo, agent);
    let reason = "claude agent abc123 (pid 99999 start 2026-12-13T09:00:00Z)";

    // From the agent's own worktree.
    lock_worktree(&s, &repo, &agent_wt, reason);
    let from_self = render_subagent(SUBAGENT_STOP_CLAUDE, &agent_wt, agent);
    let ran = s.run_with_input(&["hook", "subagent-stop"], None, &[], from_self.as_bytes());
    assert_eq!(
        (ran.code, ran.stdout.as_str(), ran.stderr.as_str()),
        (0, "", "")
    );
    assert!(!is_worktree_locked(&s, &repo, &agent_wt));

    // From another linked worktree.
    let other_wt = s.add_worktree(&repo, "other");
    lock_worktree(&s, &repo, &agent_wt, reason);
    let from_other = render_subagent(SUBAGENT_STOP_CLAUDE, &other_wt, agent);
    let ran = s.run_with_input(&["hook", "subagent-stop"], None, &[], from_other.as_bytes());
    assert_eq!(
        (ran.code, ran.stdout.as_str(), ran.stderr.as_str()),
        (0, "", "")
    );
    assert!(!is_worktree_locked(&s, &repo, &agent_wt));
    assert!(!hooks_log_path(&s).exists());
}

#[test]
fn test_subagent_stop_leaves_human_other_agent_and_unlocked_worktrees_alone() {
    let s = Sandbox::new();
    let repo = s.repo(&[]);
    let agent = "abc123";
    let agent_wt = add_claude_agent_worktree(&s, &repo, agent);
    let payload = render_subagent(SUBAGENT_STOP_CLAUDE, &repo, agent);

    // Human lock stays locked.
    lock_worktree(&s, &repo, &agent_wt, "alice since 2026-12-13T09:00:00Z");
    let ran = s.run_with_input(&["hook", "subagent-stop"], None, &[], payload.as_bytes());
    assert_eq!(
        (ran.code, ran.stdout.as_str(), ran.stderr.as_str()),
        (0, "", "")
    );
    assert!(is_worktree_locked(&s, &repo, &agent_wt));

    // Another Claude agent's lock stays locked.
    s.git(&repo, &["worktree", "unlock", &agent_wt]);
    lock_worktree(
        &s,
        &repo,
        &agent_wt,
        "claude agent other999 (pid 88888 start 2026-12-13T09:00:00Z)",
    );
    let ran = s.run_with_input(&["hook", "subagent-stop"], None, &[], payload.as_bytes());
    assert_eq!(
        (ran.code, ran.stdout.as_str(), ran.stderr.as_str()),
        (0, "", "")
    );
    assert!(is_worktree_locked(&s, &repo, &agent_wt));

    // Already-unlocked worktree is a silent no-op.
    s.git(&repo, &["worktree", "unlock", &agent_wt]);
    let ran = s.run_with_input(&["hook", "subagent-stop"], None, &[], payload.as_bytes());
    assert_eq!(
        (ran.code, ran.stdout.as_str(), ran.stderr.as_str()),
        (0, "", "")
    );
    assert!(read_events(&s, &repo).is_empty());
    assert!(!hooks_log_path(&s).exists());
}

#[test]
fn test_subagent_stop_ignores_unmatched_unlisted_and_invalid_payloads() {
    let s = Sandbox::new();
    let repo = s.repo(&[]);
    let agent = "abc123";
    let agent_wt = add_claude_agent_worktree(&s, &repo, agent);
    lock_worktree(
        &s,
        &repo,
        &agent_wt,
        "claude agent agent-abc123 (pid 99999 start 2026-12-13T09:00:00Z)",
    );

    // Unlisted directory named like an agent worktree must match nothing.
    fs::create_dir_all(join(&repo, ".claude/worktrees/agent-def456")).expect("mkdir unlisted");

    let cases = [
        render_subagent(SUBAGENT_STOP_CLAUDE, &repo, "def456"),
        render_subagent(SUBAGENT_STOP_TRAVERSAL, &repo, agent),
        render_subagent(SUBAGENT_STOP_MISSING_AGENT, &repo, agent),
        render_subagent(SUBAGENT_STOP_WRONG_EVENT, &repo, agent),
        SUBAGENT_STOP_MALFORMED.to_owned(),
        String::new(),
    ];

    for payload in cases {
        let ran = s.run_with_input(&["hook", "subagent-stop"], None, &[], payload.as_bytes());
        assert_eq!(
            (ran.code, ran.stdout.as_str(), ran.stderr.as_str()),
            (0, "", ""),
            "payload: {payload:?}"
        );
    }
    assert!(is_worktree_locked(&s, &repo, &agent_wt));
    assert!(!hooks_log_path(&s).exists());
}

#[test]
fn test_subagent_stop_exits_0_silently_and_logs_when_unlock_fails() {
    let s = Sandbox::new();
    let repo = s.repo(&[]);
    let agent = "abc123";
    let agent_wt = add_claude_agent_worktree(&s, &repo, agent);
    lock_worktree(
        &s,
        &repo,
        &agent_wt,
        "claude agent agent-abc123 (pid 99999 start 2026-12-13T09:00:00Z)",
    );

    // Empty PATH prevents spawning `git worktree unlock`, exercising the failure log path.
    let empty_bin = join(&s.tmp, "empty-bin");
    fs::create_dir_all(&empty_bin).expect("empty bin");
    let payload = render_subagent(SUBAGENT_STOP_CLAUDE, &repo, agent);
    let ran = s.run_with_input(
        &["hook", "subagent-stop"],
        None,
        &[("PATH", &empty_bin)],
        payload.as_bytes(),
    );
    assert_eq!(
        (ran.code, ran.stdout.as_str(), ran.stderr.as_str()),
        (0, "", "")
    );
    let log = sandbox::read(&hooks_log_path(&s).to_string_lossy());
    assert!(log.contains(" SubagentStop: "), "{log}");
}

// SessionStart ----------------------------------------------------------------

#[test]
fn test_session_start_emits_claude_envelope_once_per_day_per_repository() {
    let s = Sandbox::new();
    let repo = s.repo(&[]);
    let agent_wt = add_claude_agent_worktree(&s, &repo, "abc123");
    write_last_sweep_report(&s, &repo, 2);

    let first_payload = render_cwd(SESSION_START_CLAUDE, &repo);
    let first = s.run_with_input(
        &["hook", "session-start"],
        None,
        &[],
        first_payload.as_bytes(),
    );
    assert_eq!((first.code, first.stderr.as_str()), (0, ""));
    let first_json: Value = serde_json::from_str(&first.stdout).expect("JSON output");
    assert_eq!(
        first_json,
        json!({
            "hookSpecificOutput": {
                "hookEventName": "SessionStart",
                "additionalContext": "repo: 2 landed worktrees locked over a day. Run git-worktree-manager status.",
            }
        })
    );

    // Second call the same day from a linked worktree of the same repository emits nothing.
    let second_payload = render_cwd(SESSION_START_CLAUDE, &agent_wt);
    let second = s.run_with_input(
        &["hook", "session-start"],
        None,
        &[],
        second_payload.as_bytes(),
    );
    assert_eq!(
        (second.code, second.stdout.as_str(), second.stderr.as_str()),
        (0, "", "")
    );

    // A different repository still emits its notice on the same day.
    let repo2 = s.repo_named("repo2", &[]);
    write_last_sweep_report(&s, &repo2, 1);
    let third_payload = render_cwd(SESSION_START_CODEX, &repo2);
    let third = s.run_with_input(
        &["hook", "session-start"],
        None,
        &[],
        third_payload.as_bytes(),
    );
    assert_eq!((third.code, third.stderr.as_str()), (0, ""));
    let third_json: Value = serde_json::from_str(&third.stdout).expect("JSON output");
    assert_eq!(
        third_json,
        json!({
            "hookSpecificOutput": {
                "hookEventName": "SessionStart",
                "additionalContext": "repo2: 1 landed worktree locked over a day. Run git-worktree-manager status.",
            }
        })
    );

    // An older daily stamp allows the notice to emit again.
    s.write(&stamp_path(&s, &repo).to_string_lossy(), "2020-01-01\n");
    let next_day = s.run_with_input(
        &["hook", "session-start"],
        None,
        &[],
        first_payload.as_bytes(),
    );
    assert_eq!((next_day.code, next_day.stderr.as_str()), (0, ""));
    assert_eq!(
        serde_json::from_str::<Value>(&next_day.stdout).expect("JSON output"),
        first_json
    );
    assert!(!hooks_log_path(&s).exists());
}

#[test]
fn test_session_start_emits_antigravity_protojson_envelope() {
    let s = Sandbox::new();
    let repo = s.repo(&[]);
    write_last_sweep_report(&s, &repo, 1);

    let payload = render_cwd(SESSION_START_ANTIGRAVITY, &repo);
    let ran = s.run_with_input(&["hook", "session-start"], None, &[], payload.as_bytes());
    assert_eq!((ran.code, ran.stderr.as_str()), (0, ""));
    let parsed: Value = serde_json::from_str(&ran.stdout).expect("JSON output");
    assert_eq!(
        parsed,
        json!({
            "injectSteps": [
                {
                    "systemMessage": {
                        "systemMessage": "repo: 1 landed worktree locked over a day. Run git-worktree-manager status.",
                    }
                }
            ]
        })
    );
}

#[test]
fn test_session_start_writes_no_stamp_when_clean_and_emits_later_same_day() {
    let s = Sandbox::new();
    let repo = s.repo(&[]);
    write_last_sweep_report(&s, &repo, 0);

    let payload = render_cwd(SESSION_START_CLAUDE, &repo);
    let clean = s.run_with_input(&["hook", "session-start"], None, &[], payload.as_bytes());
    assert_eq!(
        (clean.code, clean.stdout.as_str(), clean.stderr.as_str()),
        (0, "", "")
    );
    assert!(!exists(&stamp_path(&s, &repo).to_string_lossy()));

    // Once an attention item appears later the same day, it is still shown.
    write_last_sweep_report(&s, &repo, 1);
    let later = s.run_with_input(&["hook", "session-start"], None, &[], payload.as_bytes());
    assert_eq!((later.code, later.stderr.as_str()), (0, ""));
    let parsed: Value = serde_json::from_str(&later.stdout).expect("JSON output");
    assert_eq!(
        parsed["hookSpecificOutput"]["additionalContext"],
        "repo: 1 landed worktree locked over a day. Run git-worktree-manager status."
    );
    assert!(exists(&stamp_path(&s, &repo).to_string_lossy()));
}

#[test]
fn test_session_start_ignores_outside_repo_wrong_event_and_malformed_json() {
    let s = Sandbox::new();
    let plain = join(&s.tmp, "plain");
    fs::create_dir_all(&plain).expect("plain dir");
    let repo = s.repo(&[]);
    write_last_sweep_report(&s, &repo, 1);

    for payload in [
        render_cwd(SESSION_START_CLAUDE, &plain),
        render_cwd(SESSION_START_WRONG_EVENT, &repo),
        SESSION_START_MALFORMED.to_owned(),
    ] {
        let ran = s.run_with_input(&["hook", "session-start"], None, &[], payload.as_bytes());
        assert_eq!(
            (ran.code, ran.stdout.as_str(), ran.stderr.as_str()),
            (0, "", ""),
            "payload: {payload:?}"
        );
    }
    assert!(!hooks_log_path(&s).exists());
}

#[test]
fn test_session_start_exits_0_silently_and_logs_on_failure() {
    let s = Sandbox::new();
    let repo = s.repo(&[]);

    // Creating `last-sweep.json` as a directory triggers an unreadable-file failure.
    let bad_last_sweep = state_dir(&s, &repo).join(LAST_SWEEP_FILE);
    fs::create_dir_all(&bad_last_sweep).expect("dir at last-sweep.json");

    let payload = render_cwd(SESSION_START_CLAUDE, &repo);
    let ran = s.run_with_input(&["hook", "session-start"], None, &[], payload.as_bytes());
    assert_eq!(
        (ran.code, ran.stdout.as_str(), ran.stderr.as_str()),
        (0, "", "")
    );
    let log = sandbox::read(&hooks_log_path(&s).to_string_lossy());
    assert!(log.contains(" SessionStart: "), "{log}");
}
