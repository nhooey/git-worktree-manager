//! Integration tests for `preview`: indexless merge chains on `preview/<name>`,
//! `--pull-request` fetching, conflict reporting, replacing an earlier preview,
//! `--worktree`, and sweep cleanup of `preview/*` branches and worktrees.

mod sandbox;

use sandbox::{Sandbox, exists, join};
use serde_json::Value;

/// Creates a branch off `origin/main` in a temporary worktree, commits one file,
/// removes the worktree, and returns the branch's tip commit SHA.
fn make_branch_commit(s: &Sandbox, repo: &str, branch: &str, file: &str, content: &str) -> String {
    let wt = s.add_worktree(repo, branch);
    let sha = s.commit(&wt, file, content);
    s.git(repo, &["worktree", "remove", &wt]);
    sha
}

#[test]
fn test_preview_merges_three_heads_matching_sequential_git_merge() {
    let s = Sandbox::new();
    let repo = s.cloned();
    let remote = s.git(&repo, &["remote", "get-url", "origin"]);
    let remote = remote.trim().to_owned();

    // Create three independent heads: PR #42 on origin, plus two local branches.
    let pr_sha = make_branch_commit(&s, &repo, "pr-42-src", "pr42.txt", "from pr 42\n");
    s.git(
        &repo,
        &["push", "origin", &format!("{pr_sha}:refs/pull/42/head")],
    );
    s.git(&repo, &["branch", "-D", "pr-42-src"]);

    let b_sha = make_branch_commit(&s, &repo, "feat-b", "b.txt", "from b\n");
    let c_sha = make_branch_commit(&s, &repo, "feat-c", "c.txt", "from c\n");

    // Dirty the main checkout's working tree to prove `preview` never touches
    // the index or worktree.
    s.write(&join(&repo, "untracked.txt"), "hands off\n");

    let ran = s.run(
        &[
            "preview",
            "combo",
            "--pull-request",
            "42",
            "feat-b",
            "feat-c",
            "--format",
            "json",
        ],
        Some(&repo),
        &[],
    );
    assert_eq!(ran.code, 0, "{}{}", ran.stderr, ran.stdout);
    let report: Value = serde_json::from_str(&ran.stdout).expect("JSON");
    assert_eq!(report["command"], "preview");
    assert_eq!(report["branch"], "preview/combo");
    assert_eq!(report["merges"].as_array().expect("merges").len(), 3);
    assert_eq!(report["merges"][0]["head"], "PR #42");
    assert_eq!(report["merges"][0]["oid"], pr_sha);
    assert_eq!(report["merges"][1]["head"], "feat-b");
    assert_eq!(report["merges"][1]["oid"], b_sha);
    assert_eq!(report["merges"][2]["head"], "feat-c");
    assert_eq!(report["merges"][2]["oid"], c_sha);

    let tip = report["tip"].as_str().expect("tip");
    assert_eq!(
        s.git(&repo, &["rev-parse", "refs/heads/preview/combo"])
            .trim(),
        tip
    );
    let preview_tree = s
        .git(&repo, &["rev-parse", "preview/combo^{tree}"])
        .trim()
        .to_owned();

    // Untracked file in the main checkout is untouched and main HEAD didn't move.
    assert!(exists(&join(&repo, "untracked.txt")));
    assert_eq!(
        s.git(&repo, &["symbolic-ref", "--short", "HEAD"]).trim(),
        "main"
    );

    // Compare against a sequential `git merge` in a scratch clone.
    let scratch = join(&s.tmp, "scratch");
    s.git(&s.tmp, &["clone", &remote, &scratch]);
    s.git(&scratch, &["fetch", "origin", "refs/pull/42/head"]);
    s.git(&scratch, &["merge", "--no-ff", "-m", "m1", "FETCH_HEAD"]);
    s.git(&scratch, &["fetch", &repo, "feat-b"]);
    s.git(&scratch, &["merge", "--no-ff", "-m", "m2", "FETCH_HEAD"]);
    s.git(&scratch, &["fetch", &repo, "feat-c"]);
    s.git(&scratch, &["merge", "--no-ff", "-m", "m3", "FETCH_HEAD"]);
    let scratch_tree = s
        .git(&scratch, &["rev-parse", "HEAD^{tree}"])
        .trim()
        .to_owned();

    assert_eq!(preview_tree, scratch_tree);
}

#[test]
fn test_preview_conflict_names_refs_and_paths_and_writes_no_branch() {
    let s = Sandbox::new();
    let repo = s.cloned();

    make_branch_commit(&s, &repo, "left", "shared.txt", "left version\n");
    make_branch_commit(&s, &repo, "right", "shared.txt", "right version\n");

    let ran = s.run(&["preview", "broken", "left", "right"], Some(&repo), &[]);
    assert_eq!(ran.code, 1, "{}{}", ran.stderr, ran.stdout);
    assert!(ran.stderr.contains("left"), "{}", ran.stderr);
    assert!(ran.stderr.contains("right"), "{}", ran.stderr);
    assert!(ran.stderr.contains("shared.txt"), "{}", ran.stderr);
    assert!(
        s.git(&repo, &["branch", "--list", "preview/broken"])
            .trim()
            .is_empty()
    );
}

#[test]
fn test_preview_replaces_earlier_preview_of_same_name() {
    let s = Sandbox::new();
    let repo = s.cloned();

    make_branch_commit(&s, &repo, "one", "one.txt", "one\n");
    make_branch_commit(&s, &repo, "two", "two.txt", "two\n");

    let first = s.run(&["preview", "daily", "one"], Some(&repo), &[]);
    assert_eq!(first.code, 0, "{}{}", first.stderr, first.stdout);
    let first_tip = s
        .git(&repo, &["rev-parse", "preview/daily"])
        .trim()
        .to_owned();

    let second = s.run(&["preview", "daily", "one", "two"], Some(&repo), &[]);
    assert_eq!(second.code, 0, "{}{}", second.stderr, second.stdout);
    let second_tip = s
        .git(&repo, &["rev-parse", "preview/daily"])
        .trim()
        .to_owned();

    assert_ne!(first_tip, second_tip);
    let files = s.git(&repo, &["ls-tree", "--name-only", "preview/daily"]);
    assert!(files.contains("one.txt"), "{files}");
    assert!(files.contains("two.txt"), "{files}");
}

#[test]
fn test_preview_worktree_creates_locked_worktree_and_sweep_cleans_preview() {
    let s = Sandbox::new();
    let repo = s.cloned();
    s.git(&repo, &["config", "worktreeManager.idle", "0s"]);

    make_branch_commit(&s, &repo, "feat-x", "x.txt", "x\n");
    make_branch_commit(&s, &repo, "feat-y", "y.txt", "y\n");

    // 1. A preview branch with no worktree is deleted by sweep.
    let bare_preview = s.run(&["preview", "no-wt", "feat-x"], Some(&repo), &[]);
    assert_eq!(
        bare_preview.code, 0,
        "{}{}",
        bare_preview.stderr, bare_preview.stdout
    );
    assert!(
        !s.git(&repo, &["branch", "--list", "preview/no-wt"])
            .trim()
            .is_empty()
    );

    let swept = s.run(&["sweep"], Some(&repo), &[]);
    assert_eq!(swept.code, 0, "{}{}", swept.stderr, swept.stdout);
    assert!(
        s.git(&repo, &["branch", "--list", "preview/no-wt"])
            .trim()
            .is_empty(),
        "sweep should delete preview/no-wt"
    );

    // 2. `--worktree` creates a locked worktree on `preview/with-wt`.
    let with_wt = s.run(
        &[
            "preview",
            "with-wt",
            "feat-y",
            "--worktree",
            "--who",
            "alice",
            "--format",
            "json",
        ],
        Some(&repo),
        &[],
    );
    assert_eq!(with_wt.code, 0, "{}{}", with_wt.stderr, with_wt.stdout);
    let wt_json: Value = serde_json::from_str(&with_wt.stdout).expect("JSON");
    let wt_path = wt_json["worktree"].as_str().expect("worktree path");
    assert!(exists(wt_path));
    assert!(exists(&join(wt_path, "y.txt")));
    let list = s.git(&repo, &["worktree", "list", "--porcelain"]);
    assert!(list.contains("locked alice since "), "{list}");

    // While locked, sweep keeps it; once released and idle, sweep removes both
    // the preview worktree and the preview branch.
    let kept = s.run(&["sweep"], Some(&repo), &[]);
    assert_eq!(kept.code, 0, "{}{}", kept.stderr, kept.stdout);
    assert!(exists(wt_path));

    let released = s.run(&["release", "--worktree", wt_path], Some(&repo), &[]);
    assert_eq!(released.code, 0, "{}{}", released.stderr, released.stdout);

    let cleaned = s.run(&["sweep"], Some(&repo), &[]);
    assert_eq!(cleaned.code, 0, "{}{}", cleaned.stderr, cleaned.stdout);
    assert!(!exists(wt_path));
    assert!(
        s.git(&repo, &["branch", "--list", "preview/with-wt"])
            .trim()
            .is_empty()
    );
}

#[test]
fn test_preview_refuses_to_replace_checked_out_preview_branch() {
    let s = Sandbox::new();
    let repo = s.cloned();

    make_branch_commit(&s, &repo, "branch-a", "a.txt", "a\n");
    make_branch_commit(&s, &repo, "branch-b", "b.txt", "b\n");

    let created = s.run(
        &[
            "preview",
            "demo",
            "branch-a",
            "--worktree",
            "--who",
            "alice",
        ],
        Some(&repo),
        &[],
    );
    assert_eq!(created.code, 0, "{}{}", created.stderr, created.stdout);
    let original_tip = s
        .git(&repo, &["rev-parse", "refs/heads/preview/demo"])
        .trim()
        .to_owned();

    let replaced = s.run(&["preview", "demo", "branch-b"], Some(&repo), &[]);
    assert_eq!(replaced.code, 1, "{}{}", replaced.stderr, replaced.stdout);
    assert!(
        replaced.stderr.contains("checked out"),
        "expected checked-out refusal, got: {}",
        replaced.stderr
    );
    assert_eq!(
        s.git(&repo, &["rev-parse", "refs/heads/preview/demo"])
            .trim(),
        original_tip
    );
}

#[test]
fn test_preview_pull_request_avoids_fetch_head_and_cleans_temp_refs() {
    let s = Sandbox::new();
    let repo = s.cloned();

    let pr_sha = make_branch_commit(&s, &repo, "pr-77-src", "pr77.txt", "from pr 77\n");
    s.git(
        &repo,
        &["push", "origin", &format!("{pr_sha}:refs/pull/77/head")],
    );
    s.git(&repo, &["branch", "-D", "pr-77-src"]);

    let fetch_head = join(&repo, ".git/FETCH_HEAD");
    if exists(&fetch_head) {
        std::fs::remove_file(&fetch_head).expect("remove FETCH_HEAD");
    }

    let ran = s.run(
        &["preview", "pr-only", "--pull-request", "77"],
        Some(&repo),
        &[],
    );
    assert_eq!(ran.code, 0, "{}{}", ran.stderr, ran.stdout);
    assert!(
        !exists(&fetch_head),
        "preview --pull-request should not write shared .git/FETCH_HEAD"
    );
    assert!(
        s.git(&repo, &["for-each-ref", "refs/git-worktree-manager/"])
            .trim()
            .is_empty(),
        "preview --pull-request should clean up temporary fetch refs"
    );
}
