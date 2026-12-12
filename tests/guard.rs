//! Integration tests for `git-worktree-manager guard`.

mod sandbox;

use sandbox::{Sandbox, join, real};
use serde_json::json;

#[test]
fn test_clean_main_checkout_on_default_branch_reminds_and_blocks() {
    let sb = Sandbox::new();
    let repo = sb.cloned();

    // Default mode is remind: warns on stderr, exits 0, stdout is empty.
    let remind = sb.run(&["guard"], Some(&repo), &[]);
    assert_eq!(remind.code, 0, "{}{}", remind.stderr, remind.stdout);
    assert!(remind.stdout.is_empty(), "stdout: {}", remind.stdout);
    assert!(
        remind.stderr.contains("warning:"),
        "stderr: {}",
        remind.stderr
    );
    assert!(
        remind.stderr.contains("origin/main"),
        "stderr: {}",
        remind.stderr
    );
    assert!(
        remind.stderr.contains("../repo.worktrees/<branch>"),
        "stderr: {}",
        remind.stderr
    );

    // Block mode: refuses on stderr, exits 1, stdout is empty.
    let block = sb.run(&["guard", "--mode", "block"], Some(&repo), &[]);
    assert_eq!(block.code, 1, "{}{}", block.stderr, block.stdout);
    assert!(block.stdout.is_empty(), "stdout: {}", block.stdout);
    assert!(
        block.stderr.contains("blocked:"),
        "stderr: {}",
        block.stderr
    );
    assert!(
        block.stderr.contains("../repo.worktrees/<branch>"),
        "stderr: {}",
        block.stderr
    );

    // JSON output in remind mode.
    let body = sb.run_json(&["guard"], Some(&repo), 0);
    assert_eq!(body["command"], "guard");
    assert_eq!(body["mode"], "remind");
    assert_eq!(body["status"], "remind");
    assert_eq!(body["triggered"], true);
    assert_eq!(body["worktree"], real(&repo));
    assert_eq!(body["worktree_kind"], "main");
    assert_eq!(body["in_worktrees_dir"], false);
    assert_eq!(body["branch"], "main");
    assert_eq!(body["default_branch"], "main");
    assert_eq!(body["dirty"], false);
    assert_eq!(body["reasons"], json!(["main-on-default-branch"]));
    assert_eq!(body["suggested_worktree"], "../repo.worktrees/<branch>");

    // JSON output in block mode exits 1 and reports status "blocked".
    let blocked_json = sb.run_json(&["guard", "--mode", "block"], Some(&repo), 1);
    assert_eq!(blocked_json["mode"], "block");
    assert_eq!(blocked_json["status"], "blocked");
    assert_eq!(blocked_json["triggered"], true);
}

#[test]
fn test_dirty_main_checkout_triggers_on_default_and_feature_branches() {
    let sb = Sandbox::new();
    let repo = sb.cloned();

    // Untracked file on default branch triggers both dirty and default-branch reasons.
    sb.write(&join(&repo, "scratch.txt"), "untracked\n");
    let body = sb.run_json(&["guard", "--mode", "block"], Some(&repo), 1);
    assert_eq!(body["triggered"], true);
    assert_eq!(body["dirty"], true);
    assert_eq!(
        body["reasons"],
        json!(["dirty-main-checkout", "main-on-default-branch"])
    );

    // Switch main checkout to a non-default branch while still dirty: still triggers.
    sb.git(&repo, &["checkout", "--quiet", "-b", "wip-feature"]);
    let feature_dirty = sb.run_json(&["guard", "--mode", "block"], Some(&repo), 1);
    assert_eq!(feature_dirty["triggered"], true);
    assert_eq!(feature_dirty["dirty"], true);
    assert_eq!(feature_dirty["branch"], "wip-feature");
    assert_eq!(feature_dirty["reasons"], json!(["dirty-main-checkout"]));

    // Commit the file so the main checkout on a non-default branch is clean: exits 0 silently.
    sb.commit(&repo, "scratch.txt", "committed\n");
    let feature_clean = sb.run(&["guard", "--mode", "block"], Some(&repo), &[]);
    assert_eq!(
        feature_clean.code, 0,
        "{}{}",
        feature_clean.stderr, feature_clean.stdout
    );
    assert!(feature_clean.stdout.is_empty());
    assert!(feature_clean.stderr.is_empty());

    // Modify a tracked file (unstaged change) on the feature branch: triggers again.
    sb.write(&join(&repo, "scratch.txt"), "modified\n");
    let modified = sb.run(&["guard", "--mode", "block"], Some(&repo), &[]);
    assert_eq!(modified.code, 1);
    assert!(modified.stderr.contains("dirty main checkout"));
}

#[test]
fn test_linked_worktree_under_worktrees_dir_exits_zero_silently() {
    let sb = Sandbox::new();
    let repo = sb.cloned();
    let wt = sb.add_worktree(&repo, "feat/isolated");

    // Clean linked worktree: silent exit 0 in both remind and block modes.
    for mode in ["remind", "block"] {
        let ran = sb.run(&["guard", "--mode", mode], Some(&wt), &[]);
        assert_eq!(ran.code, 0, "mode={mode}: {}{}", ran.stderr, ran.stdout);
        assert!(ran.stdout.is_empty(), "stdout: {}", ran.stdout);
        assert!(ran.stderr.is_empty(), "stderr: {}", ran.stderr);
    }

    // Dirty linked worktree under *.worktrees/ still exits 0 silently.
    sb.write(&join(&wt, "work.txt"), "in progress\n");
    let dirty_wt = sb.run(&["guard", "--mode", "block"], Some(&wt), &[]);
    assert_eq!(dirty_wt.code, 0, "{}{}", dirty_wt.stderr, dirty_wt.stdout);
    assert!(dirty_wt.stdout.is_empty());
    assert!(dirty_wt.stderr.is_empty());

    // Subdirectory inside linked worktree also exits 0 silently and reports JSON metadata.
    let subdir = join(&wt, "nested/sub");
    std::fs::create_dir_all(&subdir).expect("subdir");
    let body = sb.run_json(&["guard", "--mode", "block"], Some(&subdir), 0);
    assert_eq!(body["triggered"], false);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["worktree"], real(&wt));
    assert_eq!(body["worktree_kind"], "linked");
    assert_eq!(body["in_worktrees_dir"], true);
    assert_eq!(body["reasons"], json!([]));
}

#[test]
fn test_repository_flag_default_branch_and_outside_repo() {
    let sb = Sandbox::new();
    let repo = sb.repo_named("local-app", &[]);
    sb.git(&repo, &["checkout", "--quiet", "-b", "trunk"]);

    // With --default-branch trunk and --repository pointing at the main checkout from outside.
    let body = sb.run_json(
        &[
            "guard",
            "--mode",
            "block",
            "--repository",
            &repo,
            "--default-branch",
            "trunk",
        ],
        Some(&sb.tmp),
        1,
    );
    assert_eq!(body["triggered"], true);
    assert_eq!(body["branch"], "trunk");
    assert_eq!(body["default_branch"], "trunk");
    assert_eq!(
        body["suggested_worktree"],
        "../local-app.worktrees/<branch>"
    );

    // Outside any git repository: exits 0 silently.
    let outside = sb.run(&["guard", "--mode", "block"], Some(&sb.tmp), &[]);
    assert_eq!(outside.code, 0, "{}{}", outside.stderr, outside.stdout);
    assert!(outside.stdout.is_empty());
    assert!(outside.stderr.is_empty());
}
