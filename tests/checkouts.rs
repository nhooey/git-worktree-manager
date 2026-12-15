mod sandbox;

use std::fs;
use std::path::Path;
use std::process::Command;

use sandbox::{Sandbox, exists, join, read};
use serde_json::{Value, json};

fn init_bare(sb: &Sandbox, path: &str) {
    fs::create_dir_all(path).expect("bare dir");
    sb.git(path, &["init", "--bare", "-b", "main"]);
}

fn init_repo(sb: &Sandbox, path: &str, remote_url: &str) {
    fs::create_dir_all(path).expect("repo dir");
    sb.git(path, &["init", "-b", "main"]);
    sb.git(path, &["remote", "add", "origin", remote_url]);
    fs::write(join(path, "README.md"), "hello\n").expect("readme");
    sb.git(path, &["add", "README.md"]);
    sb.git(path, &["commit", "-m", "initial commit"]);
}

#[test]
fn test_checkouts_move_repairs_worktrees_quarantines_state_leaves_compat_symlink_and_is_idempotent()
{
    let sb = Sandbox::new();
    let canonical_root = join(&sb.tmp, "git");
    let legacy_root = join(&sb.tmp, "legacy");
    fs::create_dir_all(&canonical_root).expect("canonical root");
    fs::create_dir_all(&legacy_root).expect("legacy root");

    // Set up Antigravity + Claude Code + Codex config files in sandbox HOME.
    let home = sb.var("HOME");
    fs::create_dir_all(join(&home, ".gemini/antigravity-cli")).expect("agy dir");
    fs::write(
        join(&home, ".gemini/antigravity-cli/settings.json"),
        r#"{"trustedWorkspaces":[]}"#,
    )
    .expect("agy settings");
    fs::write(join(&home, ".claude.json"), r#"{"projects":{}}"#).expect("claude settings");
    fs::create_dir_all(join(&home, ".codex")).expect("codex dir");
    fs::write(join(&home, ".codex/config.toml"), "").expect("codex settings");

    // Create a legacy checkout with a linked sibling worktree, dirty file, .idea, and .direnv.
    let old_repo = join(&legacy_root, "old-app");
    init_repo(&sb, &old_repo, "https://github.com/nhooey/old-app.git");
    let old_wt_container = format!("{old_repo}.worktrees");
    let old_wt = join(&old_wt_container, "feat-branch");
    fs::create_dir_all(&old_wt_container).expect("wt container");
    sb.git(
        &old_repo,
        &["worktree", "add", "-b", "feat-branch", &old_wt],
    );

    // Dirty tracked file + untracked file must survive the same-FS move intact.
    fs::write(join(&old_repo, "README.md"), "dirty edit\n").expect("dirty");
    fs::write(join(&old_repo, "untracked.txt"), "keep me\n").expect("untracked");
    fs::create_dir_all(join(&old_repo, ".idea")).expect(".idea");
    fs::write(join(&old_repo, ".idea/workspace.xml"), "<xml/>").expect("idea file");
    fs::create_dir_all(join(&old_repo, ".direnv")).expect(".direnv");

    // Create a second repo already at canonical path whose core.hooksPath points into old_repo.
    let consumer_repo = join(&canonical_root, "github/nhooey/consumer");
    init_repo(&sb, &consumer_repo, "git@github.com:nhooey/consumer.git");
    sb.git(
        &consumer_repo,
        &[
            "config",
            "--local",
            "core.hooksPath",
            &join(&old_repo, "hooks"),
        ],
    );

    // Create an unmanaged repo that must never be touched.
    let unmanaged_repo = join(&legacy_root, "stray-repo");
    init_repo(&sb, &unmanaged_repo, "git@github.com:other/stray-repo.git");

    // Create a ~/code directory with only a symlink and .DS_Store, plus a target dir.
    let code_link = join(&home, "code");
    let code_target = join(&sb.tmp, "nix-code-tree");
    fs::create_dir_all(&code_target).expect("code target");
    fs::create_dir_all(join(&code_link, "by-owner")).expect("code dir");
    fs::write(join(&code_link, ".DS_Store"), "").expect(".DS_Store");
    std::os::unix::fs::symlink(&consumer_repo, join(&code_link, "by-owner/consumer"))
        .expect("old symlink");

    // Write the canonical multi-forge catalog JSON.
    let catalog_path = join(&sb.tmp, "catalog.json");
    let catalog = json!({
        "schema_version": 1,
        "repositories": [
            {
                "archived": false,
                "checkout_policy": "present",
                "clone_url": "git@github.com:nhooey/new-app.git",
                "default_branch": "main",
                "fork": false,
                "id": { "forge": "github", "owner": "nhooey", "repo": "new-app" },
                "moved_from": [
                    { "forge": "github", "owner": "nhooey", "repo": "old-app" }
                ],
                "provenance": ["github/repos.nix"],
                "topics": ["rust"],
                "upstream": null
            },
            {
                "archived": false,
                "checkout_policy": "present",
                "clone_url": "git@github.com:nhooey/consumer.git",
                "default_branch": "main",
                "fork": false,
                "id": { "forge": "github", "owner": "nhooey", "repo": "consumer" },
                "moved_from": [],
                "provenance": ["github/repos.nix"],
                "topics": ["nix"],
                "upstream": null
            }
        ]
    });
    fs::write(
        &catalog_path,
        serde_json::to_string_pretty(&catalog).expect("json"),
    )
    .expect("write catalog");

    // 1. Status observes without counting `.worktrees/` as standalone repos.
    let status = sb.run(
        &[
            "checkouts",
            "status",
            "--catalog",
            &catalog_path,
            "--root",
            &canonical_root,
            "--legacy-root",
            &legacy_root,
            "--format",
            "json",
        ],
        Some(&sb.tmp),
        &[],
    );
    assert_eq!(status.code, 0, "stderr: {}", status.stderr);
    let status_json: Value = serde_json::from_str(&status.stdout).expect("status json");
    assert_eq!(
        status_json["observed"]["checkouts"]
            .as_array()
            .expect("arr")
            .len(),
        3
    );

    // 2. Plan emits a valid bash script supporting --dry-run.
    let script_path = join(&sb.tmp, "migrate.sh");
    let plan_run = sb.run(
        &[
            "checkouts",
            "plan",
            "--catalog",
            &catalog_path,
            "--root",
            &canonical_root,
            "--legacy-root",
            &legacy_root,
            "--emit-script",
            &script_path,
            "--code-symlink",
            &code_link,
            "--code-target",
            &code_target,
            "--format",
            "json",
        ],
        Some(&sb.tmp),
        &[],
    );
    assert_eq!(plan_run.code, 0, "stderr: {}", plan_run.stderr);
    assert!(exists(&script_path));
    let bash_check = Command::new("bash")
        .args(["-n", &script_path])
        .status()
        .expect("bash -n");
    assert!(
        bash_check.success(),
        "emitted script has invalid bash syntax"
    );
    let dry_run = Command::new("bash")
        .args([&script_path, "--dry-run"])
        .output()
        .expect("bash --dry-run");
    assert!(
        dry_run.status.success(),
        "script --dry-run failed: {}",
        String::from_utf8_lossy(&dry_run.stderr)
    );

    // 3. Apply carries out the move, worktree repair, quarantine, hooksPath rewrite, compat symlink, trust registration, and ~/code swap.
    let apply = sb.run(
        &[
            "checkouts",
            "apply",
            "--catalog",
            &catalog_path,
            "--root",
            &canonical_root,
            "--legacy-root",
            &legacy_root,
            "--code-symlink",
            &code_link,
            "--code-target",
            &code_target,
            "--format",
            "json",
        ],
        Some(&sb.tmp),
        &[],
    );
    assert_eq!(
        apply.code, 0,
        "stderr: {}\nstdout: {}",
        apply.stderr, apply.stdout
    );

    let new_repo = join(&canonical_root, "github/nhooey/new-app");
    let new_wt = join(&format!("{new_repo}.worktrees"), "feat-branch");
    assert!(exists(&new_repo));
    assert!(exists(&new_wt));
    assert_eq!(read(&join(&new_repo, "README.md")), "dirty edit\n");
    assert_eq!(read(&join(&new_repo, "untracked.txt")), "keep me\n");
    assert!(!exists(&join(&new_repo, ".idea")));
    assert!(exists(&join(&new_repo, ".idea.pre-move")));
    assert!(!exists(&join(&new_repo, ".direnv")));
    assert!(exists(&join(&new_repo, ".direnv.pre-move")));

    // Compatibility symlink left at old path pointing to new path.
    assert_eq!(
        fs::read_link(&old_repo).expect("compat symlink"),
        Path::new(&new_repo)
    );

    // Origin URL updated to SSH canonical URL.
    let origin = sb.git(
        &new_repo,
        &["config", "--local", "--get", "remote.origin.url"],
    );
    assert_eq!(origin.trim(), "git@github.com:nhooey/new-app.git");

    // Linked worktree works after repair.
    let wt_rev = sb.git(&new_wt, &["rev-parse", "--is-inside-work-tree"]);
    assert_eq!(wt_rev.trim(), "true");

    // Cross-repo core.hooksPath rewritten.
    let hooks = sb.git(
        &consumer_repo,
        &["config", "--local", "--get", "core.hooksPath"],
    );
    assert_eq!(hooks.trim(), join(&new_repo, "hooks"));

    // ~/code atomically swapped to symlink.
    assert_eq!(
        fs::read_link(&code_link).expect("code symlink"),
        Path::new(&code_target)
    );

    // Unmanaged repo untouched.
    assert!(exists(&unmanaged_repo));

    // Workspace trust registered across all installed harnesses.
    assert!(read(&join(&home, ".gemini/antigravity-cli/settings.json")).contains(&new_repo));
    assert!(read(&join(&home, ".claude.json")).contains(&new_repo));
    assert!(read(&join(&home, ".codex/config.toml")).contains(&new_repo));

    // 4. Verify passes cleanly on second observation (compat symlink ignored -> empty actionable diff).
    let verify = sb.run(
        &[
            "checkouts",
            "verify",
            "--catalog",
            &catalog_path,
            "--root",
            &canonical_root,
            "--legacy-root",
            &legacy_root,
            "--format",
            "json",
        ],
        Some(&sb.tmp),
        &[],
    );
    assert_eq!(
        verify.code, 0,
        "stderr: {}\nstdout: {}",
        verify.stderr, verify.stdout
    );
}

#[test]
fn test_checkouts_retire_archives_to_bare_backup_before_confirmed_removal_and_keeps_dirty() {
    let sb = Sandbox::new();
    let canonical_root = join(&sb.tmp, "git");
    let retired_clean = join(&canonical_root, "github/nhooey/retired-clean");
    let retired_dirty = join(&canonical_root, "github/nhooey/retired-dirty");
    init_repo(
        &sb,
        &retired_clean,
        "git@github.com:nhooey/retired-clean.git",
    );
    init_repo(
        &sb,
        &retired_dirty,
        "git@github.com:nhooey/retired-dirty.git",
    );
    fs::write(join(&retired_dirty, "untracked.txt"), "precious\n").expect("untracked");

    let catalog_path = join(&sb.tmp, "catalog.json");
    let catalog = json!({
        "schema_version": 1,
        "repositories": [
            {
                "archived": true,
                "checkout_policy": "absent",
                "clone_url": "git@github.com:nhooey/retired-clean.git",
                "default_branch": "main",
                "fork": false,
                "id": { "forge": "github", "owner": "nhooey", "repo": "retired-clean" },
                "moved_from": [],
                "provenance": ["github/repos.nix"],
                "topics": [],
                "upstream": null
            },
            {
                "archived": true,
                "checkout_policy": "absent",
                "clone_url": "git@github.com:nhooey/retired-dirty.git",
                "default_branch": "main",
                "fork": false,
                "id": { "forge": "github", "owner": "nhooey", "repo": "retired-dirty" },
                "moved_from": [],
                "provenance": ["github/repos.nix"],
                "topics": [],
                "upstream": null
            }
        ]
    });
    fs::write(
        &catalog_path,
        serde_json::to_string_pretty(&catalog).expect("json"),
    )
    .expect("catalog");

    let apply = sb.run(
        &[
            "checkouts",
            "apply",
            "--catalog",
            &catalog_path,
            "--root",
            &canonical_root,
            "--confirm-retire",
            "--format",
            "json",
        ],
        Some(&sb.tmp),
        &[],
    );
    assert_eq!(
        apply.code, 0,
        "stderr: {}\nstdout: {}",
        apply.stderr, apply.stdout
    );

    let home = sb.var("HOME");
    let backup_clean = join(&home, "backups/git-archive/nhooey/retired-clean.git");
    let backup_dirty = join(&home, "backups/git-archive/nhooey/retired-dirty.git");
    assert!(
        exists(&backup_clean),
        "clean repo must be archived in bare backup"
    );
    assert!(
        !exists(&retired_clean),
        "clean confirmed retired repo should be removed after archive"
    );

    assert!(
        exists(&backup_dirty),
        "dirty repo commits must still be archived"
    );
    assert!(
        exists(&retired_dirty),
        "dirty retired repo must NEVER be removed"
    );
}

#[test]
fn test_checkouts_clone_missing_repo_from_local_bare_remote() {
    let sb = Sandbox::new();
    let bare = join(&sb.tmp, "remotes/demo.git");
    init_bare(&sb, &bare);
    let seed = join(&sb.tmp, "seed");
    init_repo(&sb, &seed, &bare);
    sb.git(&seed, &["push", "-u", "origin", "main"]);

    let canonical_root = join(&sb.tmp, "git");
    let catalog_path = join(&sb.tmp, "catalog.json");
    let catalog = json!({
        "schema_version": 1,
        "repositories": [
            {
                "archived": false,
                "checkout_policy": "present",
                "clone_url": bare,
                "default_branch": "main",
                "fork": false,
                "id": { "forge": "github", "owner": "nhooey", "repo": "demo" },
                "moved_from": [],
                "provenance": ["github/repos.nix"],
                "topics": [],
                "upstream": null
            }
        ]
    });
    fs::write(
        &catalog_path,
        serde_json::to_string_pretty(&catalog).expect("json"),
    )
    .expect("catalog");

    let apply = sb.run(
        &[
            "checkouts",
            "apply",
            "--catalog",
            &catalog_path,
            "--root",
            &canonical_root,
            "--format",
            "json",
        ],
        Some(&sb.tmp),
        &[],
    );
    assert_eq!(
        apply.code, 0,
        "stderr: {}\nstdout: {}",
        apply.stderr, apply.stdout
    );
    let cloned = join(&canonical_root, "github/nhooey/demo");
    assert!(exists(&join(&cloned, "README.md")));
}
