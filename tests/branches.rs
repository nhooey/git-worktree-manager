//! `branches`, run as the binary over temporary bare-remote sandbox
//! repositories: report-first dry run, selective `--apply`, squash/rebase
//! merge detection, conflict-free rebases with `--force-with-lease`, stack
//! detection, flags, and archive-before-delete guarantees.

mod sandbox;

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use git_worktree_manager::backup;
use sandbox::{Sandbox, join, real};
use serde_json::Value;

fn backup_root(s: &Sandbox) -> String {
    join(&s.var("HOME"), "backups/git-archive")
}

fn cloned_backup(s: &Sandbox) -> String {
    let owner = Path::new(&s.tmp).file_name().expect("a name");
    join(
        &backup_root(s),
        &format!("{}/repo.remote.git", owner.to_string_lossy()),
    )
}

fn archives(s: &Sandbox, backup: &str) -> BTreeMap<String, String> {
    if !Path::new(backup).exists() {
        return BTreeMap::new();
    }
    s.git(
        backup,
        &["for-each-ref", "--format=%(refname) %(objectname)"],
    )
    .lines()
    .filter_map(|line| line.split_once(' '))
    .filter(|(name, _)| name.starts_with(backup::ARCHIVE_PREFIX))
    .map(|(name, oid)| (name.to_owned(), oid.to_owned()))
    .collect()
}

fn local_branches(s: &Sandbox, repo: &str) -> Vec<String> {
    s.git(
        repo,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads"],
    )
    .lines()
    .map(str::to_owned)
    .collect()
}

fn remote_branches(s: &Sandbox, remote: &str) -> BTreeMap<String, String> {
    s.git(
        remote,
        &[
            "for-each-ref",
            "--format=%(refname:short) %(objectname)",
            "refs/heads",
        ],
    )
    .lines()
    .filter_map(|line| line.split_once(' '))
    .map(|(name, oid)| (name.to_owned(), oid.to_owned()))
    .collect()
}

#[test]
fn test_squash_and_rebase_merges_are_archived_before_deletion() {
    let s = Sandbox::new();
    let repo = s.cloned();
    let remote = real(&join(&s.tmp, "repo.remote.git"));
    let backup = cloned_backup(&s);

    // 1. Direct ancestor merge branch.
    s.git(&repo, &["checkout", "--quiet", "-b", "direct", "main"]);
    let direct_tip = s.commit(&repo, "direct.txt", "direct\n");
    s.git(&repo, &["checkout", "--quiet", "main"]);
    s.git(
        &repo,
        &[
            "merge",
            "--quiet",
            "--no-ff",
            "-m",
            "merge direct",
            "direct",
        ],
    );

    // 2. Squash-merged branch (pushed to origin too).
    s.git(&repo, &["checkout", "--quiet", "-b", "squashed", "main"]);
    let squash_tip = s.commit(&repo, "squash.txt", "squash\n");
    s.git(&repo, &["push", "--quiet", "origin", "squashed"]);
    s.git(&repo, &["checkout", "--quiet", "main"]);
    s.git(&repo, &["merge", "--quiet", "--squash", "squashed"]);
    s.git(&repo, &["commit", "--quiet", "-m", "squash squashed"]);

    // 3. Rebase-merged branch (main advances, then branch commit is rebased onto main).
    s.git(&repo, &["checkout", "--quiet", "-b", "rebased", "main"]);
    let rebase_tip = s.commit(&repo, "rebased.txt", "rebased\n");
    s.git(&repo, &["checkout", "--quiet", "main"]);
    s.commit(&repo, "main-advance.txt", "advance\n");
    s.git(&repo, &["cherry-pick", "--quiet", "rebased"]);
    s.git(&repo, &["push", "--quiet", "origin", "main"]);

    // Dry-run report detects all three and changes nothing.
    let report = s.run_json(&["branches"], Some(&repo), 0);
    assert_eq!(report["command"], "branches");
    assert_eq!(report["dry_run"], true);
    assert!(!Path::new(&backup).exists());

    let actions = report["actions"].as_array().expect("actions");
    let find_action = |kind: &str, branch: &str| {
        actions
            .iter()
            .find(|a| a["action"] == kind && a["branch"] == branch)
            .unwrap_or_else(|| panic!("missing {kind} {branch} in {actions:#?}"))
    };
    let direct_act = find_action("delete-local", "direct");
    assert_eq!(direct_act["merged"], "ancestor");
    assert_eq!(direct_act["archive_ref"], Value::Null);
    assert_eq!(direct_act["outcome"], "planned");

    let squash_local = find_action("delete-local", "squashed");
    assert_eq!(squash_local["merged"], "squash-or-rebase");
    assert!(
        squash_local["archive_ref"]
            .as_str()
            .expect("archive ref")
            .starts_with("refs/archive/squashed/")
    );

    let squash_remote = find_action("delete-remote", "squashed");
    assert_eq!(squash_remote["merged"], "squash-or-rebase");
    assert!(squash_remote["archive_ref"].is_string());

    let rebase_local = find_action("delete-local", "rebased");
    assert_eq!(rebase_local["merged"], "squash-or-rebase");
    assert!(rebase_local["archive_ref"].is_string());

    // Markdown format renders cleanly.
    let md = s.run(&["branches", "--format", "markdown"], Some(&repo), &[]);
    assert_eq!((md.code, md.stderr.as_str()), (0, ""));
    assert!(
        md.stdout.contains("# Branch tidy (dry run)"),
        "{}",
        md.stdout
    );
    assert!(
        md.stdout.contains("| `delete-local` | `squashed` |"),
        "{}",
        md.stdout
    );

    // Apply ONLY `squashed` first: `direct` and `rebased` remain untouched.
    let applied_one = s.run_json(&["branches", "--apply", "squashed"], Some(&repo), 0);
    assert_eq!(applied_one["dry_run"], false);
    let locals = local_branches(&s, &repo);
    assert!(!locals.contains(&"squashed".to_owned()));
    assert!(locals.contains(&"direct".to_owned()));
    assert!(locals.contains(&"rebased".to_owned()));
    assert!(!remote_branches(&s, &remote).contains_key("squashed"));

    // Both squash commit and rebase commit will be in the canonical backup once applied.
    let archived = archives(&s, &backup);
    assert!(
        archived.values().any(|oid| oid == &squash_tip),
        "squash tip missing from backup: {archived:?}"
    );

    // Apply remaining actions.
    let applied_rest = s.run_json(&["branches", "--apply"], Some(&repo), 0);
    assert_eq!(applied_rest["dry_run"], false);
    let locals_after = local_branches(&s, &repo);
    assert_eq!(locals_after, vec!["main".to_owned()]);
    let archived_after = archives(&s, &backup);
    assert!(
        archived_after.values().any(|oid| oid == &rebase_tip),
        "rebase tip missing from backup: {archived_after:?}"
    );
    assert!(
        !archived_after.values().any(|oid| oid == &direct_tip),
        "ancestor-merged commit needs no archive: {archived_after:?}"
    );
}

#[test]
fn test_conflict_free_rebase_pushes_with_lease_and_flags_stacks_conflicts_diverged_and_worktrees() {
    let s = Sandbox::new();
    let repo = s.cloned();
    let remote = real(&join(&s.tmp, "repo.remote.git"));

    // 1. Clean branch in sync with origin -> rebased and pushed with lease.
    s.git(&repo, &["checkout", "--quiet", "-b", "clean", "main"]);
    let clean_old = s.commit(&repo, "clean.txt", "clean\n");
    s.git(&repo, &["push", "--quiet", "origin", "clean"]);

    // 2. Conflicting branch -> flagged as conflict.
    s.git(&repo, &["checkout", "--quiet", "-b", "conflicting", "main"]);
    s.commit(&repo, "shared.txt", "branch version\n");

    // 3. Stacked branches -> both flagged as stacked.
    s.git(
        &repo,
        &["checkout", "--quiet", "-b", "stack-parent", "main"],
    );
    s.commit(&repo, "parent.txt", "parent\n");
    s.git(
        &repo,
        &["checkout", "--quiet", "-b", "stack-child", "stack-parent"],
    );
    s.commit(&repo, "child.txt", "child\n");

    // 4. Diverged branch -> flagged as diverged.
    s.git(&repo, &["checkout", "--quiet", "-b", "diverged", "main"]);
    s.commit(&repo, "div.txt", "remote side\n");
    s.git(&repo, &["push", "--quiet", "origin", "diverged"]);
    s.git(&repo, &["reset", "--quiet", "--hard", "main"]);
    s.commit(&repo, "div.txt", "local side\n");

    // 5. Branch checked out in another worktree -> flagged as checked-out.
    s.git(&repo, &["checkout", "--quiet", "main"]);
    let wt = s.add_worktree(&repo, "in-worktree");
    s.commit(&wt, "wt.txt", "wt\n");

    // Advance main on origin so every branch above is behind base.
    s.git(&repo, &["checkout", "--quiet", "main"]);
    let new_main = s.commit(&repo, "shared.txt", "main version\n");
    s.git(&repo, &["push", "--quiet", "origin", "main"]);

    let report = s.run_json(&["branches"], Some(&repo), 0);
    let actions = report["actions"].as_array().expect("actions");
    assert_eq!(actions.len(), 1, "{actions:#?}");
    assert_eq!(actions[0]["action"], "rebase");
    assert_eq!(actions[0]["branch"], "clean");
    assert_eq!(actions[0]["old_oid"], clean_old.as_str());
    assert_eq!(actions[0]["onto_oid"], new_main.as_str());
    assert_eq!(actions[0]["push_remote"], "origin");

    let flags: BTreeMap<&str, &str> = report["flags"]
        .as_array()
        .expect("flags")
        .iter()
        .map(|f| {
            (
                f["branch"].as_str().expect("branch"),
                f["kind"].as_str().expect("kind"),
            )
        })
        .collect();
    assert_eq!(flags.get("conflicting"), Some(&"conflict"));
    assert_eq!(flags.get("stack-parent"), Some(&"stacked"));
    assert_eq!(flags.get("stack-child"), Some(&"stacked"));
    assert_eq!(flags.get("diverged"), Some(&"diverged"));
    assert_eq!(flags.get("in-worktree"), Some(&"checked-out"));

    // Apply the conflict-free rebase and verify local + remote moved onto new_main.
    let applied = s.run_json(&["branches", "--apply"], Some(&repo), 0);
    assert_eq!(applied["actions"][0]["outcome"], "done");
    let clean_new = s
        .git(&repo, &["rev-parse", "refs/heads/clean"])
        .trim()
        .to_owned();
    assert_ne!(clean_new, clean_old);
    assert_eq!(
        s.git(&repo, &["rev-parse", "refs/heads/clean^"]).trim(),
        new_main
    );
    assert_eq!(remote_branches(&s, &remote).get("clean"), Some(&clean_new));
}

#[test]
fn test_failed_archive_refuses_to_delete_unlanded_branch() {
    use std::os::unix::fs::PermissionsExt;

    let s = Sandbox::new();
    let repo = s.cloned();
    s.git(&repo, &["checkout", "--quiet", "-b", "squashed", "main"]);
    let tip = s.commit(&repo, "squash.txt", "squash\n");
    s.git(&repo, &["checkout", "--quiet", "main"]);
    s.git(&repo, &["merge", "--quiet", "--squash", "squashed"]);
    s.git(&repo, &["commit", "--quiet", "-m", "squash"]);
    s.git(&repo, &["push", "--quiet", "origin", "main"]);

    // Make the backup root read-only so archiving fails.
    let root = backup_root(&s);
    fs::create_dir_all(&root).expect("backup root");
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).expect("read-only");

    let applied = s.run_json(&["branches", "--apply"], Some(&repo), 1);
    assert_eq!(applied["actions"][0]["outcome"], "failed");
    assert!(
        applied["actions"][0]["error"]
            .as_str()
            .expect("error")
            .contains("archive failed before delete")
    );
    // The branch MUST still exist at its original tip.
    assert_eq!(
        s.git(&repo, &["rev-parse", "refs/heads/squashed"]).trim(),
        tip
    );

    fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).expect("writable again");
}
