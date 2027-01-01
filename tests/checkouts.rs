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
    let home = sb.var("HOME");
    let canonical_root = join(&home, "code/repos");
    let workspaces_root = join(&home, "code/workspaces");
    let legacy_root = join(&home, "git");
    fs::create_dir_all(&legacy_root).expect("legacy root");

    // Set up Antigravity + Claude Code + Codex config files in sandbox HOME.
    fs::create_dir_all(join(&home, ".gemini/antigravity-cli")).expect("agy dir");
    fs::write(
        join(&home, ".gemini/antigravity-cli/settings.json"),
        r#"{"trustedWorkspaces":[]}"#,
    )
    .expect("agy settings");
    fs::write(join(&home, ".claude.json"), r#"{"projects":{}}"#).expect("claude settings");
    fs::create_dir_all(join(&home, ".codex")).expect("codex dir");
    fs::write(join(&home, ".codex/config.toml"), "").expect("codex settings");

    // Create a legacy checkout under ~/git with a linked sibling worktree, dirty file, .idea, and .direnv.
    let old_repo = join(&legacy_root, "github/nhooey/old-app");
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

    // Create a second repo already at ~/code/repos whose core.hooksPath points into old_repo.
    let consumer_repo = join(&canonical_root, "github.com/nhooey/consumer");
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

    // Create a ~/code/views directory with only a symlink and .DS_Store, plus a target dir.
    let views_link = join(&home, "code/views");
    let views_target = join(&sb.tmp, "nix-code-views");
    fs::create_dir_all(&views_target).expect("views target");
    fs::create_dir_all(join(&views_link, "by-owner")).expect("views dir");
    fs::write(join(&views_link, ".DS_Store"), "").expect(".DS_Store");
    std::os::unix::fs::symlink(&consumer_repo, join(&views_link, "by-owner/consumer"))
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
                "id": { "forge": "github.com", "owner": "nhooey", "repo": "new-app" },
                "moved_from": [
                    { "forge": "github.com", "owner": "nhooey", "repo": "old-app" }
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
                "id": { "forge": "github.com", "owner": "nhooey", "repo": "consumer" },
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

    // Configure layout via ~/.config/git-worktree-manager/config.yaml (verifying
    // YAML config loading rather than hardcoded layout defaults).
    let config_dir = join(&sb.var("XDG_CONFIG_HOME"), "git-worktree-manager");
    fs::create_dir_all(&config_dir).expect("config dir");
    let config_yaml = serde_yaml_ng::to_string(&serde_json::json!({
        "repos-root": canonical_root,
        "workspaces-root": workspaces_root,
        "views-symlink": views_link,
    }))
    .expect("yaml");
    fs::write(join(&config_dir, "config.yaml"), config_yaml).expect("write config.yaml");

    // 1. Status loads repos-root and workspaces-root from config.yaml without
    // counting `.worktrees/` as standalone repos.
    let status = sb.run(
        &[
            "checkouts",
            "status",
            "--catalog",
            &catalog_path,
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
    assert_eq!(status_json["canonical_root"], canonical_root);
    assert_eq!(status_json["workspaces_root"], workspaces_root);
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
            "--legacy-root",
            &legacy_root,
            "--emit-script",
            &script_path,
            "--code-symlink",
            &views_link,
            "--code-target",
            &views_target,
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

    // 3. Apply carries out the move, worktree relocation to ~/code/workspaces,
    // repair, quarantine, hooksPath rewrite, compat symlink, trust registration,
    // and ~/code/views swap.
    let apply = sb.run(
        &[
            "checkouts",
            "apply",
            "--catalog",
            &catalog_path,
            "--legacy-root",
            &legacy_root,
            "--code-symlink",
            &views_link,
            "--code-target",
            &views_target,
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

    let new_repo = join(&canonical_root, "github.com/nhooey/new-app");
    let new_ws_container = join(&workspaces_root, "github.com/nhooey/new-app");
    let new_wt = join(&new_ws_container, "feat-branch");
    assert!(exists(&new_repo));
    assert!(exists(&new_wt));
    assert!(!exists(&old_wt_container));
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

    // Linked worktree works under ~/code/workspaces after repair.
    let wt_rev = sb.git(&new_wt, &["rev-parse", "--is-inside-work-tree"]);
    assert_eq!(wt_rev.trim(), "true");

    // Cross-repo core.hooksPath rewritten.
    let hooks = sb.git(
        &consumer_repo,
        &["config", "--local", "--get", "core.hooksPath"],
    );
    assert_eq!(hooks.trim(), join(&new_repo, "hooks"));

    // ~/code/views atomically swapped to symlink while ~/code stays a real directory.
    assert!(
        fs::symlink_metadata(join(&home, "code"))
            .expect("code dir")
            .is_dir()
    );
    assert_eq!(
        fs::read_link(&views_link).expect("views symlink"),
        Path::new(&views_target)
    );

    // Unmanaged repo untouched.
    assert!(exists(&unmanaged_repo));

    // Workspace trust registered for ~/code/repos/..., ~/code/workspaces/...,
    // AND the specific relocated <workspace> path across all installed harnesses.
    let agy_cfg = read(&join(&home, ".gemini/antigravity-cli/settings.json"));
    assert!(agy_cfg.contains(&new_repo));
    assert!(agy_cfg.contains(&new_ws_container));
    assert!(agy_cfg.contains(&new_wt));
    let claude_cfg = read(&join(&home, ".claude.json"));
    assert!(claude_cfg.contains(&new_repo));
    assert!(claude_cfg.contains(&new_ws_container));
    assert!(claude_cfg.contains(&new_wt));
    let codex_cfg = read(&join(&home, ".codex/config.toml"));
    assert!(codex_cfg.contains(&new_repo));
    assert!(codex_cfg.contains(&new_ws_container));
    assert!(codex_cfg.contains(&new_wt));

    // 4. Verify passes cleanly on second observation (compat symlink and ~/code/workspaces ignored).
    let verify = sb.run(
        &[
            "checkouts",
            "verify",
            "--catalog",
            &catalog_path,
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
fn test_checkouts_refuses_swapping_code_parent_dir_when_repos_live_under_it() {
    let sb = Sandbox::new();
    let home = sb.var("HOME");
    let code_dir = join(&home, "code");
    let views_target = join(&sb.tmp, "nix-code-views");
    fs::create_dir_all(&views_target).expect("views target");

    let catalog_path = join(&sb.tmp, "catalog.json");
    let catalog = json!({
        "schema_version": 1,
        "repositories": []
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
            "--repos-root",
            &join(&code_dir, "repos"),
            "--workspaces-root",
            &join(&code_dir, "workspaces"),
            "--code-symlink",
            &code_dir,
            "--code-target",
            &views_target,
            "--format",
            "json",
        ],
        Some(&sb.tmp),
        &[],
    );
    assert_ne!(apply.code, 0, "swapping ancestor dir must fail preflight");
    let parsed: Value = serde_json::from_str(&apply.stdout).expect("apply json");
    assert_eq!(parsed["apply"]["preflight"]["ok"], false);
    assert_eq!(
        parsed["apply"]["preflight"]["issues"][0]["kind"],
        "unsafe-code-dir"
    );
}

#[test]
fn test_checkouts_requires_explicit_repos_root_when_unconfigured() {
    let sb = Sandbox::new();
    let catalog_path = join(&sb.tmp, "catalog.json");
    fs::write(&catalog_path, r#"{"schema_version":1,"repositories":[]}"#).expect("catalog");
    let status = sb.run(
        &["checkouts", "status", "--catalog", &catalog_path],
        Some(&sb.tmp),
        &[],
    );
    assert_ne!(status.code, 0, "unconfigured repos_root must fail cleanly");
    assert!(
        status.stderr.contains("--repos-root"),
        "stderr: {}",
        status.stderr
    );
}

#[test]
fn test_checkouts_retire_archives_to_bare_backup_before_confirmed_removal_and_keeps_dirty() {
    let sb = Sandbox::new();
    let canonical_root = join(&sb.tmp, "git");
    let retired_clean = join(&canonical_root, "github.com/nhooey/retired-clean");
    let retired_dirty = join(&canonical_root, "github.com/nhooey/retired-dirty");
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
                "id": { "forge": "github.com", "owner": "nhooey", "repo": "retired-clean" },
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
                "id": { "forge": "github.com", "owner": "nhooey", "repo": "retired-dirty" },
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
                "id": { "forge": "github.com", "owner": "nhooey", "repo": "demo" },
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
    let cloned = join(&canonical_root, "github.com/nhooey/demo");
    assert!(exists(&join(&cloned, "README.md")));
}

#[test]
fn test_checkouts_relocates_all_four_worktree_layouts_and_only_missing_flag() {
    let sb = Sandbox::new();
    let home = sb.var("HOME");
    let legacy_root = join(&home, "git");
    fs::create_dir_all(&legacy_root).expect("legacy root");

    // Set up a legacy repo with worktrees across all 4 layouts plus
    // `worktree.useRelativePaths = true` to verify relative `gitdir:` handling.
    let old_repo = join(&legacy_root, "git.example.com/acme/infra/service");
    init_repo(&sb, &old_repo, "git@git.example.com:acme/infra/service.git");
    sb.git(
        &old_repo,
        &["config", "--local", "worktree.useRelativePaths", "true"],
    );

    let wt_sibling = join(&format!("{old_repo}.worktrees"), "wt-sibling");
    let wt_in_repo = join(&old_repo, ".worktrees/wt-in-repo");
    let wt_claude = join(&old_repo, ".claude/worktrees/wt-claude");
    let wt_agy = join(&home, ".gemini/antigravity-cli/worktrees/tf/wt-agy");
    for (branch, path) in [
        ("feat-sibling", &wt_sibling),
        ("feat-in-repo", &wt_in_repo),
        ("feat-claude", &wt_claude),
        ("feat-agy", &wt_agy),
    ] {
        if let Some(parent) = Path::new(path).parent() {
            fs::create_dir_all(parent).expect("wt parent");
        }
        sb.git(&old_repo, &["worktree", "add", "-b", branch, path]);
    }

    // Also set up a local bare remote for a second `missing` repo to test `--only-missing`.
    let bare = join(&sb.tmp, "remotes/extra.git");
    init_bare(&sb, &bare);
    let seed = join(&sb.tmp, "seed-extra");
    init_repo(&sb, &seed, &bare);
    sb.git(&seed, &["push", "-u", "origin", "main"]);

    let catalog_path = join(&sb.tmp, "catalog.json");
    let catalog = json!({
        "schema_version": 1,
        "repositories": [
            {
                "archived": false,
                "checkout_policy": "present",
                "clone_url": "git@git.example.com:acme/infra/service.git",
                "default_branch": "main",
                "fork": false,
                "id": { "forge": "git.example.com", "owner": "acme/infra", "repo": "service" },
                "moved_from": [],
                "provenance": ["gitlab"],
                "topics": [],
                "upstream": null
            },
            {
                "archived": false,
                "checkout_policy": "present",
                "clone_url": bare,
                "default_branch": "main",
                "fork": false,
                "id": { "forge": "github.com", "owner": "nhooey", "repo": "extra" },
                "moved_from": [],
                "provenance": ["github"],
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

    let repos_root = join(&home, "dev/repos");
    let workspaces_root = join(&home, "dev/workspaces");
    let env_vars = [
        ("GIT_WORKTREE_MANAGER_REPOS_ROOT", repos_root.as_str()),
        (
            "GIT_WORKTREE_MANAGER_WORKSPACES_ROOT",
            workspaces_root.as_str(),
        ),
    ];

    // 1. `--only-missing` clones `extra` without moving `service`.
    let only_missing = sb.run(
        &[
            "checkouts",
            "apply",
            "--catalog",
            &catalog_path,
            "--legacy-root",
            &legacy_root,
            "--only-missing",
            "--format",
            "json",
        ],
        Some(&sb.tmp),
        &env_vars,
    );
    assert_eq!(
        only_missing.code, 0,
        "stderr: {}\nstdout: {}",
        only_missing.stderr, only_missing.stdout
    );
    assert!(exists(&join(
        &repos_root,
        "github.com/nhooey/extra/README.md"
    )));
    assert!(
        fs::symlink_metadata(&old_repo)
            .expect("old_repo still dir")
            .is_dir(),
        "--only-missing must not move misplaced repos"
    );

    // 2. Full apply relocates `service` and all 4 worktree layouts with explicit repair.
    let full_apply = sb.run(
        &[
            "checkouts",
            "apply",
            "--catalog",
            &catalog_path,
            "--legacy-root",
            &legacy_root,
            "--format",
            "json",
        ],
        Some(&sb.tmp),
        &env_vars,
    );
    assert_eq!(
        full_apply.code, 0,
        "stderr: {}\nstdout: {}",
        full_apply.stderr, full_apply.stdout
    );
    let ws_base = join(&workspaces_root, "git.example.com/acme/infra/service");
    for slug in ["wt-sibling", "wt-in-repo", "wt-claude", "wt-agy"] {
        let relocated = join(&ws_base, slug);
        assert!(exists(&relocated), "missing {relocated}");
        let inside = sb.git(&relocated, &["rev-parse", "--is-inside-work-tree"]);
        assert_eq!(inside.trim(), "true", "{relocated} not valid after repair");
    }
}
