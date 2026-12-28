//! Integration tests for the worker commands: `new`, `claim`, `release`,
//! `finish` (current-worktree unlock and `--commit-uncommitted`), and
//! `recover` (from local backup archive and from the log alone).

mod sandbox;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

use git_worktree_manager::names::{self, EVENTS_FILE};
use sandbox::{Sandbox, exists, join, real};
use serde_json::{Value, json};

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

#[test]
fn test_new_decouples_workspace_from_branch_allocates_in_workspaces_root_and_registers_trust() {
    let s = Sandbox::new();
    let home = s.var("HOME");
    let repos_root = join(&home, "code/repos");
    let workspaces_root = join(&home, "code/workspaces");

    // Place a cloned repo under ~/code/repos/<fqdn>/<ns>/<repo>.
    let seed = s.cloned();
    let repo = join(&repos_root, "github.com/nhooey/app");
    fs::create_dir_all(Path::new(&repo).parent().expect("parent")).expect("repos parent");
    fs::rename(&seed, &repo).expect("move repo into code/repos");
    let repo_real = real(&repo);

    // Pre-trust the parent repository checkout in Antigravity so linked
    // worktrees created by `new` inherit trust across installed harnesses.
    fs::create_dir_all(join(&home, ".gemini/antigravity-cli")).expect("agy dir");
    fs::write(
        join(&home, ".gemini/antigravity-cli/settings.json"),
        serde_json::to_string(&json!({
            "theme": "dark",
            "trustedWorkspaces": [repo_real]
        }))
        .expect("agy json"),
    )
    .expect("agy settings");
    fs::write(
        join(&home, ".claude.json"),
        r#"{"numStartups":3,"projects":{}}"#,
    )
    .expect("claude settings");
    fs::create_dir_all(join(&home, ".codex")).expect("codex dir");
    fs::write(join(&home, ".codex/config.toml"), "").expect("codex settings");

    // 1. Neutral fallback (no repos_root/workspaces_root configured):
    //    `--branch feat/neutral-check` creates sibling `<repo>.worktrees/feat--neutral-check`.
    let neutral = s.run(
        &["new", "--branch", "feat/neutral-check", "--who", "alice"],
        Some(&repo),
        &[],
    );
    assert_eq!(neutral.code, 0, "{}{}", neutral.stderr, neutral.stdout);
    let expected_neutral = real(&format!("{repo}.worktrees/feat--neutral-check"));
    assert_eq!(neutral.stdout.trim(), expected_neutral);

    // 2. With `--repos-root` + `--workspaces-root`:
    //    `--branch feat/foo-bar` derives flat slug `feat--foo-bar` under
    //    `<workspaces_root>/github.com/nhooey/app/feat--foo-bar` and prints path.
    let ran = s.run(
        &[
            "new",
            "--branch",
            "feat/foo-bar",
            "--repos-root",
            &repos_root,
            "--workspaces-root",
            &workspaces_root,
            "--who",
            "alice",
        ],
        Some(&repo),
        &[],
    );
    assert_eq!(ran.code, 0, "{}{}", ran.stderr, ran.stdout);
    let allocated = ran.stdout.trim();
    let expected = real(&join(
        &workspaces_root,
        "github.com/nhooey/app/feat--foo-bar",
    ));
    assert_eq!(allocated, expected);
    assert!(exists(allocated));

    // Per-workspace trust registered for the exact created workspace path,
    // never wholesale-trusting `repos_root` or `workspaces_root`.
    let claude = sandbox::read(&join(&home, ".claude.json"));
    assert!(claude.contains(allocated), "claude: {claude}");
    assert!(!claude.contains(&format!("\"{workspaces_root}\"")));
    let codex = sandbox::read(&join(&home, ".codex/config.toml"));
    assert!(codex.contains(allocated), "codex: {codex}");
    let agy = sandbox::read(&join(&home, ".gemini/antigravity-cli/settings.json"));
    assert!(agy.contains(allocated), "agy: {agy}");

    // 3. Explicit `--workspace custom-slug` decouples directory from slash branch
    //    (loaded via environment variables).
    let custom = s.run(
        &[
            "new",
            "--branch",
            "feat/deep/rate-limit",
            "--workspace",
            "custom-slug",
            "--who",
            "alice",
            "--format",
            "json",
        ],
        Some(&repo),
        &[
            ("GIT_WORKTREE_MANAGER_REPOS_ROOT", repos_root.as_str()),
            (
                "GIT_WORKTREE_MANAGER_WORKSPACES_ROOT",
                workspaces_root.as_str(),
            ),
        ],
    );
    assert_eq!(custom.code, 0, "{}{}", custom.stderr, custom.stdout);
    let report: Value = serde_json::from_str(&custom.stdout).expect("JSON");
    assert_eq!(report["branch"], "feat/deep/rate-limit");
    assert_eq!(report["workspace"], "custom-slug");
    assert_eq!(
        report["worktree"].as_str().expect("wt"),
        real(&join(&workspaces_root, "github.com/nhooey/app/custom-slug"))
    );

    // 3. Invalid `--workspace` slugs (`/`, `..`, empty) are rejected cleanly.
    for bad in ["feat/nested", "..", "a..b", ""] {
        let rejected = s.run(
            &[
                "new",
                "--branch",
                "feat/rejected-case",
                "--workspace",
                bad,
                "--who",
                "alice",
            ],
            Some(&repo),
            &[],
        );
        assert_ne!(rejected.code, 0, "bad slug {bad:?} should be rejected");
    }
}

#[test]
fn test_new_never_auto_trusts_untrusted_parent_and_noop_when_claude_json_missing() {
    let s = Sandbox::new();
    let home = s.var("HOME");
    let repos_root = join(&home, "code/repos");
    let workspaces_root = join(&home, "code/workspaces");

    // Place an untrusted repository checkout (e.g. a fork or third-party clone)
    // alongside a separate trusted repository.
    let seed = s.cloned();
    let fork_repo = join(&repos_root, "github.com/example-org/third-party-fork");
    fs::create_dir_all(Path::new(&fork_repo).parent().expect("parent")).expect("repos parent");
    fs::rename(&seed, &fork_repo).expect("move fork repo");

    let other_trusted = join(&repos_root, "github.com/example-org/trusted-owned");
    fs::create_dir_all(join(&home, ".gemini/antigravity-cli")).expect("agy dir");
    let agy_path = join(&home, ".gemini/antigravity-cli/settings.json");
    let claude_path = join(&home, ".claude.json");
    let codex_path = join(&home, ".codex/config.toml");
    fs::create_dir_all(join(&home, ".codex")).expect("codex dir");

    let initial_agy = serde_json::to_string_pretty(&json!({
        "theme": "dark",
        "trustedWorkspaces": [other_trusted]
    }))
    .expect("agy json");
    let initial_claude = serde_json::to_string_pretty(&json!({
        "numStartups": 5,
        "projects": {
            other_trusted.clone(): { "hasTrustDialogAccepted": true }
        }
    }))
    .expect("claude json");
    let initial_codex = format!("[projects.\"{other_trusted}\"]\ntrust_level = \"trusted\"\n");

    fs::write(&agy_path, &initial_agy).expect("write agy");
    fs::write(&claude_path, &initial_claude).expect("write claude");
    fs::write(&codex_path, &initial_codex).expect("write codex");

    // Creating a linked worktree from an untrusted parent succeeds, but must
    // NOT register the worktree in any harness config.
    let ran = s.run(
        &[
            "new",
            "--branch",
            "feat/fork-fix",
            "--repos-root",
            &repos_root,
            "--workspaces-root",
            &workspaces_root,
            "--who",
            "alice",
        ],
        Some(&fork_repo),
        &[],
    );
    assert_eq!(ran.code, 0, "{}{}", ran.stderr, ran.stdout);
    let fork_wt = ran.stdout.trim();
    assert!(exists(fork_wt));
    assert_eq!(sandbox::read(&agy_path), initial_agy);
    assert_eq!(sandbox::read(&claude_path), initial_claude);
    assert_eq!(sandbox::read(&codex_path), initial_codex);

    // Even when a parent IS trusted in Antigravity, missing `~/.claude.json`
    // (with `~/.claude/` directory present) must stay a strict no-op.
    fs::remove_file(&claude_path).expect("remove claude.json");
    fs::create_dir_all(join(&home, ".claude")).expect("create .claude dir");
    let fork_real = real(&fork_repo);
    fs::write(
        &agy_path,
        serde_json::to_string_pretty(&json!({
            "trustedWorkspaces": [fork_real]
        }))
        .expect("agy json"),
    )
    .expect("trust fork explicitly in agy");

    let second = s.run(
        &[
            "new",
            "--branch",
            "feat/no-claude-json",
            "--repos-root",
            &repos_root,
            "--workspaces-root",
            &workspaces_root,
            "--who",
            "alice",
        ],
        Some(&fork_repo),
        &[],
    );
    assert_eq!(second.code, 0, "{}{}", second.stderr, second.stdout);
    let second_wt = second.stdout.trim();
    assert!(sandbox::read(&agy_path).contains(second_wt));
    assert!(
        !exists(&claude_path),
        "must not synthesize missing .claude.json"
    );
}

#[test]
fn test_sweep_prunes_deleted_worktree_trust_entries_preserving_parent_and_dry_run() {
    let s = Sandbox::new();
    let home = s.var("HOME");
    let repos_root = join(&home, "code/repos");
    let workspaces_root = join(&home, "code/workspaces");

    let seed = s.cloned();
    let repo = join(&repos_root, "github.com/example-org/app");
    fs::create_dir_all(Path::new(&repo).parent().expect("parent")).expect("repos parent");
    fs::rename(&seed, &repo).expect("move repo");
    let repo_real = real(&repo);

    // Allow immediate sweeping of unlocked landed worktrees in this test repo.
    s.git(&repo, &["config", "worktreeManager.idle", "0s"]);

    let agy_path = join(&home, ".gemini/antigravity-cli/settings.json");
    let claude_path = join(&home, ".claude.json");
    let codex_path = join(&home, ".codex/config.toml");
    fs::create_dir_all(join(&home, ".gemini/antigravity-cli")).expect("agy dir");
    fs::create_dir_all(join(&home, ".codex")).expect("codex dir");

    fs::write(
        &agy_path,
        serde_json::to_string_pretty(&json!({
            "theme": "dark",
            "trustedWorkspaces": [repo_real.clone()]
        }))
        .expect("agy json"),
    )
    .expect("write agy");
    fs::write(
        &claude_path,
        serde_json::to_string_pretty(&json!({
            "numStartups": 7,
            "projects": {
                repo_real.clone(): {
                    "allowedTools": ["Read"],
                    "hasTrustDialogAccepted": true
                }
            }
        }))
        .expect("claude json"),
    )
    .expect("write claude");
    fs::set_permissions(&claude_path, fs::Permissions::from_mode(0o600)).expect("chmod 600");
    fs::write(
        &codex_path,
        format!("model = \"o3\"\n\n[projects.\"{repo_real}\"]\ntrust_level = \"trusted\"\n"),
    )
    .expect("write codex");

    // Create two worktrees from the trusted parent: one to sweep, one kept locked.
    let landed = s.run(
        &[
            "new",
            "--branch",
            "feat/landed-work",
            "--repos-root",
            &repos_root,
            "--workspaces-root",
            &workspaces_root,
            "--who",
            "alice",
        ],
        Some(&repo),
        &[],
    );
    assert_eq!(landed.code, 0, "{}{}", landed.stderr, landed.stdout);
    let landed_wt = landed.stdout.trim().to_owned();

    let active = s.run(
        &[
            "new",
            "--branch",
            "feat/active-work",
            "--repos-root",
            &repos_root,
            "--workspaces-root",
            &workspaces_root,
            "--who",
            "alice",
        ],
        Some(&repo),
        &[],
    );
    assert_eq!(active.code, 0, "{}{}", active.stderr, active.stdout);
    let active_wt = active.stdout.trim().to_owned();

    // Release the landed worktree's lock so `sweep` removes it (its HEAD equals origin/main).
    let rel = s.run(&["release", "--worktree", &landed_wt], Some(&repo), &[]);
    assert_eq!(rel.code, 0, "{}{}", rel.stderr, rel.stdout);

    // 1. `sweep --dry-run` must NOT prune any trust entries.
    let dry = s.run(&["sweep", "--dry-run"], Some(&repo), &[]);
    assert_eq!(dry.code, 0, "{}{}", dry.stderr, dry.stdout);
    assert!(exists(&landed_wt));
    assert!(sandbox::read(&agy_path).contains(&landed_wt));
    assert!(sandbox::read(&claude_path).contains(&landed_wt));
    assert!(sandbox::read(&codex_path).contains(&landed_wt));

    // 2. Real `sweep` deletes `landed_wt` and prunes ONLY its exact trust entries.
    let swept = s.run(&["sweep"], Some(&repo), &[]);
    assert_eq!(swept.code, 0, "{}{}", swept.stderr, swept.stdout);
    assert!(!exists(&landed_wt), "landed worktree should be removed");
    assert!(exists(&active_wt), "locked worktree must remain");

    let agy_after: Value = serde_json::from_str(&sandbox::read(&agy_path)).expect("agy json");
    assert_eq!(agy_after["theme"], "dark");
    assert_eq!(
        agy_after["trustedWorkspaces"],
        json!([repo_real, active_wt])
    );

    let claude_after: Value =
        serde_json::from_str(&sandbox::read(&claude_path)).expect("claude json");
    assert_eq!(claude_after["numStartups"], 7);
    let projects = claude_after["projects"].as_object().expect("projects");
    assert!(!projects.contains_key(&landed_wt));
    assert_eq!(projects[&repo_real]["hasTrustDialogAccepted"], true);
    assert_eq!(projects[&repo_real]["allowedTools"], json!(["Read"]));
    assert_eq!(projects[&active_wt]["hasTrustDialogAccepted"], true);
    let claude_mode = fs::metadata(&claude_path)
        .expect("claude meta")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        claude_mode, 0o600,
        ".claude.json mode must be preserved across atomic writes"
    );

    let codex_after = sandbox::read(&codex_path);
    assert!(codex_after.contains("model = \"o3\""));
    assert!(codex_after.contains(&format!("[projects.\"{repo_real}\"]")));
    assert!(codex_after.contains(&format!("[projects.\"{active_wt}\"]")));
    assert!(!codex_after.contains(&format!("[projects.\"{landed_wt}\"]")));
}

#[test]
fn test_release_accepts_path_flag_and_positional_path_and_new_accepts_base_alias() {
    let s = Sandbox::new();
    let repo = s.cloned();
    s.git(&repo, &["config", "worktreeManager.idle", "0s"]);

    // `new --base <ref>` works as an alias for `--from <ref>`.
    let created_base = s.run(
        &[
            "new",
            "feat-from-base",
            "--base",
            "origin/main",
            "--who",
            "alice",
            "--format",
            "json",
        ],
        Some(&repo),
        &[],
    );
    assert_eq!(
        created_base.code, 0,
        "{}{}",
        created_base.stderr, created_base.stdout
    );
    let base_report: Value = serde_json::from_str(&created_base.stdout).expect("JSON");
    assert_eq!(base_report["from"], "origin/main");
    let wt_one = base_report["worktree"]
        .as_str()
        .expect("worktree path")
        .to_owned();

    // `release --path <dir>` unlocks the named worktree.
    let rel_path = s.run(
        &["release", "--path", &wt_one, "--format", "json"],
        Some(&repo),
        &[],
    );
    assert_eq!(rel_path.code, 0, "{}{}", rel_path.stderr, rel_path.stdout);
    let rel_path_json: Value = serde_json::from_str(&rel_path.stdout).expect("JSON");
    assert_eq!(rel_path_json["released"], true);
    assert_eq!(rel_path_json["worktree"], wt_one.as_str());
    assert_eq!(rel_path_json["action"], "remove");

    // Positional `release <dir>` also unlocks the named worktree.
    let created_pos = s.run(
        &[
            "new",
            "feat-pos-release",
            "--who",
            "bob",
            "--format",
            "json",
        ],
        Some(&repo),
        &[],
    );
    assert_eq!(
        created_pos.code, 0,
        "{}{}",
        created_pos.stderr, created_pos.stdout
    );
    let wt_two = serde_json::from_str::<Value>(&created_pos.stdout).expect("JSON")["worktree"]
        .as_str()
        .expect("worktree path")
        .to_owned();

    let rel_pos = s.run(&["release", &wt_two, "--format", "json"], Some(&repo), &[]);
    assert_eq!(rel_pos.code, 0, "{}{}", rel_pos.stderr, rel_pos.stdout);
    let rel_pos_json: Value = serde_json::from_str(&rel_pos.stdout).expect("JSON");
    assert_eq!(rel_pos_json["released"], true);
    assert_eq!(rel_pos_json["worktree"], wt_two.as_str());
    assert_eq!(rel_pos_json["action"], "remove");

    // Passing both positional path and `--path` is a usage error (exit 2).
    let conflict = s.run(&["release", &wt_one, "--path", &wt_two], Some(&repo), &[]);
    assert_eq!(conflict.code, 2, "{}{}", conflict.stderr, conflict.stdout);
}
