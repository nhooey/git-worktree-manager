//! Integration tests for the worker commands: `new`, `claim`, `release`,
//! `finish` (current-worktree unlock and `--commit-uncommitted`), and
//! `recover` (from local backup archive and from the log alone).

mod sandbox;

use std::fs;
use std::path::Path;

use git_worktree_manager::names::{self, EVENTS_FILE};
use sandbox::{Sandbox, exists, join, real};
use serde_json::Value;

fn state_dir(s: &Sandbox, repo: &str) -> std::path::PathBuf {
    let common = s.git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    );
    names::state_dir(&s.environment(), Path::new(&real(common.trim()))).expect("state dir")
}

fn events(s: &Sandbox, repo: &str) -> Vec<Value> {
    let path = state_dir(s, repo).join(EVENTS_FILE);
    if !path.exists() {
        return Vec::new();
    }
    sandbox::read(&path.to_string_lossy())
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|line| serde_json::from_str(line).expect("JSON event"))
        .collect()
}

#[test]
fn test_new_creates_locked_worktree_with_since_reason_and_logs() {
    let s = Sandbox::new();
    let repo = s.cloned();
    let ran = s.run(
        &["new", "feat-new", "--who", "alice", "--format", "json"],
        Some(&repo),
        &[],
    );
    assert_eq!(ran.code, 0, "{}{}", ran.stderr, ran.stdout);
    let report: Value = serde_json::from_str(&ran.stdout).expect("JSON");
    assert_eq!(report["command"], "new");
    assert_eq!(report["branch"], "feat-new");
    assert_eq!(report["from"], "origin/main");
    let wt_path = report["worktree"].as_str().expect("worktree path");
    assert!(exists(wt_path));
    let reason = report["reason"].as_str().expect("reason");
    assert!(reason.starts_with("alice since "), "{reason}");
    assert!(reason.ends_with('Z'), "{reason}");

    // Git sees the worktree as locked with that exact reason.
    let list = s.git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(list.contains(&format!("locked {reason}")), "{list}");

    // The log records `worktree-new`.
    let logged = events(&s, &repo);
    assert!(
        logged
            .iter()
            .any(|e| e["event"] == "worktree-new" && e["branch"] == "feat-new"),
        "{logged:#?}"
    );
    assert!(report.get("warnings").is_none(), "{report:#}");
}

#[test]
fn test_new_warns_when_main_checkout_is_on_merged_feature_branch() {
    let s = Sandbox::new();
    let repo = s.cloned();
    s.git(&repo, &["checkout", "--quiet", "-b", "old-feat"]);
    s.commit(&repo, "feat.txt", "feat\n");
    s.git(&repo, &["push", "--quiet", "origin", "old-feat:main"]);
    s.git(&repo, &["fetch", "--quiet", "origin"]);

    let ran = s.run(
        &["new", "next-feat", "--who", "alice", "--format", "json"],
        Some(&repo),
        &[],
    );
    assert_eq!(ran.code, 0, "{}{}", ran.stderr, ran.stdout);
    assert!(
        ran.stderr
            .contains("parked on merged feature branch old-feat"),
        "{}",
        ran.stderr
    );
    let report: Value = serde_json::from_str(&ran.stdout).expect("JSON");
    assert_eq!(report["warnings"][0]["code"], "main-on-merged-branch");
    assert!(exists(report["worktree"].as_str().expect("worktree path")));
}

#[test]
fn test_new_warns_when_main_checkout_is_behind_origin_default() {
    let s = Sandbox::new();
    let repo = s.cloned();
    let adv = s.add_worktree(&repo, "advance");
    s.commit(&adv, "ahead.txt", "ahead\n");
    s.git(&adv, &["push", "--quiet", "origin", "advance:main"]);
    s.git(&repo, &["fetch", "--quiet", "origin"]);

    let ran = s.run(
        &["new", "fresh-feat", "--who", "alice", "--format", "json"],
        Some(&repo),
        &[],
    );
    assert_eq!(ran.code, 0, "{}{}", ran.stderr, ran.stdout);
    assert!(
        ran.stderr.contains("1 commit behind origin/main"),
        "{}",
        ran.stderr
    );
    let report: Value = serde_json::from_str(&ran.stdout).expect("JSON");
    assert_eq!(report["warnings"][0]["code"], "main-behind-default");
    assert!(exists(report["worktree"].as_str().expect("worktree path")));
}

#[test]
fn test_new_rejects_invalid_branch_names_without_creating_worktree() {
    let s = Sandbox::new();
    let repo = s.cloned();
    let _existing = s.add_worktree(&repo, "rate-limit-cache");

    for (name, expected_fragment) in [
        ("2026-04-rate-limit", "date prefix"),
        ("JIRA-1234", "bare ticket ID"),
        ("tmp-2", "generic word"),
        ("wip2", "generic word"),
        ("rate-limit-cache-2", "existing branch"),
        ("rate-limit-cache2", "existing branch"),
        ("rate_limit_cache", "underscores"),
        ("rateLimitCache", "camelCase"),
        ("fix", "fewer than 2"),
    ] {
        let ran = s.run(
            &["new", name, "--who", "alice", "--format", "json"],
            Some(&repo),
            &[],
        );
        assert_eq!(ran.code, 1, "{name}: {}{}", ran.stderr, ran.stdout);
        assert!(
            ran.stderr.contains(expected_fragment),
            "{name}: {}",
            ran.stderr
        );
        assert!(
            ran.stderr.contains("--allow-name"),
            "{name}: {}",
            ran.stderr
        );
        let report: Value = serde_json::from_str(&ran.stdout).expect("JSON");
        assert_eq!(report["command"], "new");
        assert_eq!(report["error"]["code"], "step-failed");
        assert!(
            s.git(&repo, &["branch", "--list", name]).trim().is_empty(),
            "{name} should not have been created"
        );
        let default_wt = format!("{repo}.worktrees/{name}");
        assert!(!exists(&default_wt), "{default_wt} should not exist");
    }
}

#[test]
fn test_new_allow_name_bypasses_branch_name_validation() {
    let s = Sandbox::new();
    let repo = s.cloned();
    let _existing = s.add_worktree(&repo, "rate-limit-cache");

    for name in ["fix", "rate-limit-cache-2"] {
        let ran = s.run(
            &[
                "new",
                name,
                "--allow-name",
                "--who",
                "alice",
                "--format",
                "json",
            ],
            Some(&repo),
            &[],
        );
        assert_eq!(ran.code, 0, "{name}: {}{}", ran.stderr, ran.stdout);
        let report: Value = serde_json::from_str(&ran.stdout).expect("JSON");
        assert_eq!(report["branch"], name);
        let wt_path = report["worktree"].as_str().expect("worktree path");
        assert!(exists(wt_path), "{name}");
    }
}

#[test]
fn test_claim_unlocked_locked_by_other_and_same_claude_agent() {
    let s = Sandbox::new();
    let repo = s.cloned();
    let wt = s.add_worktree(&repo, "claim-me");

    // Claiming an unlocked worktree locks it with a well-formed reason.
    let ran = s.run(
        &["claim", "--who", "worker-1", "--format", "json"],
        Some(&wt),
        &[],
    );
    assert_eq!(ran.code, 0, "{}{}", ran.stderr, ran.stdout);
    let report: Value = serde_json::from_str(&ran.stdout).expect("JSON");
    assert_eq!(report["already_held"], false);
    assert!(
        report["reason"]
            .as_str()
            .expect("reason")
            .starts_with("worker-1 since ")
    );

    // Claiming a worktree locked by someone else is refused with the lock's reason.
    let refused = s.run(&["claim", "--who", "worker-2"], Some(&wt), &[]);
    assert_eq!(refused.code, 1, "{}{}", refused.stderr, refused.stdout);
    assert!(
        refused.stderr.contains("worker-1 since "),
        "{}",
        refused.stderr
    );

    // Unlock and apply a Claude Code lock; claiming for the same agent succeeds as already_held.
    s.git(&repo, &["worktree", "unlock", &wt]);
    let claude_reason = "claude agent agent-42 (pid 99999 start 2026-11-19T09:00:00Z)";
    s.git(&repo, &["worktree", "lock", "--reason", claude_reason, &wt]);
    let same = s.run(
        &[
            "claim",
            "--who",
            "claude session agent-42 pid 99999",
            "--format",
            "json",
        ],
        Some(&wt),
        &[],
    );
    assert_eq!(same.code, 0, "{}{}", same.stderr, same.stdout);
    let same_report: Value = serde_json::from_str(&same.stdout).expect("JSON");
    assert_eq!(same_report["already_held"], true);
    assert_eq!(same_report["reason"], claude_reason);

    // Claiming for a different agent is refused.
    let other = s.run(
        &["claim", "--who", "claude session agent-99 pid 12345"],
        Some(&wt),
        &[],
    );
    assert_eq!(other.code, 1, "{}{}", other.stderr, other.stdout);
    assert!(
        other.stderr.contains("claude agent agent-42"),
        "{}",
        other.stderr
    );
}

#[test]
fn test_release_prints_verdicts_and_respects_if_claude_agent() {
    let s = Sandbox::new();
    let repo = s.cloned();
    s.git(&repo, &["config", "worktreeManager.idle", "0s"]);

    // Landed worktree: releasing prints removable verdict.
    let landed = s.add_worktree(&repo, "rel-landed");
    s.git(
        &repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "claude agent a1 (pid 111 start 2026-11-19T09:00:00Z)",
            &landed,
        ],
    );
    // Wrong --if-claude-agent leaves it locked.
    let kept_lock = s.run(
        &["release", "--if-claude-agent", "a2", "--format", "json"],
        Some(&landed),
        &[],
    );
    assert_eq!(
        kept_lock.code, 0,
        "{}{}",
        kept_lock.stderr, kept_lock.stdout
    );
    let kept_json: Value = serde_json::from_str(&kept_lock.stdout).expect("JSON");
    assert_eq!(kept_json["released"], false);
    assert_eq!(kept_json["action"], "keep");

    // Matching --if-claude-agent unlocks it and reports removable.
    let released = s.run(
        &["release", "--if-claude-agent", "a1", "--by", "SubagentStop"],
        Some(&landed),
        &[],
    );
    assert_eq!(released.code, 0, "{}{}", released.stderr, released.stdout);
    assert!(
        released
            .stdout
            .contains("verdict: removable at the next sweep"),
        "{}",
        released.stdout
    );
    let logged = events(&s, &repo);
    assert!(
        logged
            .iter()
            .any(|e| e["event"] == "lock-release" && e["by"] == "SubagentStop"),
        "{logged:#?}"
    );

    // Claude Code's `claude agent agent-<id>` lock matches bare `<id>`, keeps
    // the subagent's commit, and leaves human locks untouched.
    let agent_wt = s.add_worktree(&repo, "agent-sub1");
    let commit = s.commit(&agent_wt, "agent.txt", "from subagent\n");
    s.git(
        &repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "claude agent agent-sub1 (pid 222 start 2026-11-19T09:00:00Z)",
            &agent_wt,
        ],
    );
    let sub_rel = s.run(
        &[
            "release",
            "--if-claude-agent",
            "sub1",
            "--by",
            "SubagentStop",
            "--format",
            "json",
        ],
        Some(&agent_wt),
        &[],
    );
    assert_eq!(sub_rel.code, 0, "{}{}", sub_rel.stderr, sub_rel.stdout);
    let sub_json: Value = serde_json::from_str(&sub_rel.stdout).expect("JSON");
    assert_eq!(sub_json["released"], true);
    assert_eq!(s.git(&agent_wt, &["rev-parse", "HEAD"]).trim(), commit);

    // Human lock stays locked when --if-claude-agent is passed.
    s.git(
        &repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "neil since 2026-11-19T09:00:00Z",
            &agent_wt,
        ],
    );
    let human_kept = s.run(
        &["release", "--if-claude-agent", "sub1", "--format", "json"],
        Some(&agent_wt),
        &[],
    );
    assert_eq!(
        human_kept.code, 0,
        "{}{}",
        human_kept.stderr, human_kept.stdout
    );
    let human_json: Value = serde_json::from_str(&human_kept.stdout).expect("JSON");
    assert_eq!(human_json["released"], false);
    assert_eq!(
        human_json["previous_reason"],
        "neil since 2026-11-19T09:00:00Z"
    );

    // `sweep --notice` prints one attention line from last-sweep.json without
    // scanning git or starting a sweep, and prints nothing when absent.
    let before_notice = s.run(
        &["sweep", "--notice", "--repository", &repo],
        Some(&repo),
        &[],
    );
    assert_eq!(
        before_notice.code, 0,
        "{}{}",
        before_notice.stderr, before_notice.stdout
    );
    assert!(before_notice.stdout.is_empty(), "{}", before_notice.stdout);

    // Write a last-sweep.json with a locked-landed attention item.
    s.git(&repo, &["config", "worktreeManager.lockReport", "0s"]);
    let landed_locked = s.add_worktree(&repo, "landed-locked");
    s.git(
        &repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "alice since 2026-01-01T00:00:00Z",
            &landed_locked,
        ],
    );
    let swept = s.run(
        &["sweep", "--unattended", "--repository", &repo],
        Some(&repo),
        &[],
    );
    assert_eq!(swept.code, 0, "{}{}", swept.stderr, swept.stdout);

    let after_notice = s.run(
        &["sweep", "--notice", "--repository", &repo],
        Some(&repo),
        &[],
    );
    assert_eq!(
        after_notice.code, 0,
        "{}{}",
        after_notice.stderr, after_notice.stdout
    );
    assert!(
        after_notice
            .stdout
            .contains("1 landed worktree locked over a day"),
        "{}",
        after_notice.stdout
    );

    // Unlanded worktree: releasing via --worktree prints kept verdict with not-landed reason.
    let unlanded = s.add_worktree(&repo, "rel-unlanded");
    s.commit(&unlanded, "work.txt", "work\n");
    s.git(
        &repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "bob since 2026-11-19T09:00:00Z",
            &unlanded,
        ],
    );
    let rel_unlanded = s.run(&["release", "--worktree", &unlanded], Some(&repo), &[]);
    assert_eq!(
        rel_unlanded.code, 0,
        "{}{}",
        rel_unlanded.stderr, rel_unlanded.stdout
    );
    assert!(
        rel_unlanded.stdout.contains("verdict: kept"),
        "{}",
        rel_unlanded.stdout
    );
    assert!(
        rel_unlanded.stdout.contains("not-landed"),
        "{}",
        rel_unlanded.stdout
    );
}

#[test]
fn test_finish_without_arg_unlocks_and_removes_landed_worktree() {
    let s = Sandbox::new();
    let repo = s.cloned();
    let wt = s.add_worktree(&repo, "finish-self");
    s.git(
        &repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "alice since 2026-11-19T09:00:00Z",
            &wt,
        ],
    );
    let ran = s.run(&["finish", "--format", "json"], Some(&wt), &[]);
    assert_eq!(ran.code, 0, "{}{}", ran.stderr, ran.stdout);
    assert!(!exists(&wt));
    assert!(
        s.git(&repo, &["branch", "--list", "finish-self"])
            .trim()
            .is_empty()
    );
}

#[test]
fn test_finish_abandon_commit_uncommitted() {
    let s = Sandbox::new();
    let repo = s.cloned();
    let wt = s.add_worktree(&repo, "abandoned-dirty");
    s.write(&join(&wt, "wip.txt"), "unfinished work\n");

    // Without --commit-uncommitted, uncommitted changes refuse abandon (exit 3).
    let refused = s.run(
        &["finish", "--abandon", "--reason", "not needed"],
        Some(&wt),
        &[],
    );
    assert_eq!(refused.code, 3, "{}{}", refused.stderr, refused.stdout);
    assert!(refused.stderr.contains("uncommitted"), "{}", refused.stderr);
    assert!(exists(&wt));

    // With --commit-uncommitted, changes are committed, archived, and removed.
    let done = s.run(
        &[
            "finish",
            "--abandon",
            "--reason",
            "not needed",
            "--commit-uncommitted",
            "--format",
            "json",
        ],
        Some(&wt),
        &[],
    );
    assert_eq!(done.code, 0, "{}{}", done.stderr, done.stdout);
    assert!(!exists(&wt));
    assert!(
        s.git(&repo, &["branch", "--list", "abandoned-dirty"])
            .trim()
            .is_empty()
    );

    // Recovering the abandoned branch restores the committed wip.txt.
    let rec = s.run(
        &["recover", "abandoned-dirty", "--format", "json"],
        Some(&repo),
        &[],
    );
    assert_eq!(rec.code, 0, "{}{}", rec.stderr, rec.stdout);
    let rec_json: Value = serde_json::from_str(&rec.stdout).expect("JSON");
    assert_eq!(rec_json["source"], "archive");
    assert_eq!(rec_json["outcome"], "done");
    let show = s.git(&repo, &["show", "abandoned-dirty:wip.txt"]);
    assert_eq!(show, "unfinished work\n");
}

#[test]
fn test_recover_from_log_alone_without_archive() {
    let s = Sandbox::new();
    let repo = s.cloned();
    let wt = s.add_worktree(&repo, "log-only");
    let tip = s.commit(&wt, "note.txt", "from log\n");
    s.git(&repo, &["worktree", "remove", &wt]);
    s.git(&repo, &["branch", "-D", "log-only"]);

    // Write a ref-deletion event into events.jsonl (as the reference-transaction hook does),
    // with no archive in the local backup.
    let state = state_dir(&s, &repo);
    fs::create_dir_all(&state).expect("state dir");
    let event = serde_json::json!({
        "time": "2026-11-19T12:00:00Z",
        "pid": 100,
        "event": "ref",
        "ref": "refs/heads/log-only",
        "old": tip,
        "new": "0".repeat(40),
    });
    s.write(
        &state.join(EVENTS_FILE).to_string_lossy(),
        &format!("{event}\n"),
    );

    let ran = s.run(
        &["recover", "log-only", "--format", "json"],
        Some(&repo),
        &[],
    );
    assert_eq!(ran.code, 0, "{}{}", ran.stderr, ran.stdout);
    let report: Value = serde_json::from_str(&ran.stdout).expect("JSON");
    assert_eq!(report["source"], "log");
    assert_eq!(report["oid"], tip);
    assert_eq!(report["outcome"], "done");
    assert_eq!(s.git(&repo, &["rev-parse", "log-only"]).trim(), tip);

    // Log records the `recover` event.
    let logged = events(&s, &repo);
    assert!(
        logged
            .iter()
            .any(|e| e["event"] == "recover" && e["branch"] == "log-only" && e["source"] == "log"),
        "{logged:#?}"
    );
}
