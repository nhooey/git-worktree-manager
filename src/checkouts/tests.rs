use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::checkouts::catalog::{
    Catalog, CatalogEntry, CheckoutPolicy, RepoId, TaxonomyRole, Visibility, parse_remote_url,
};
use crate::checkouts::diff::{Conflict, DeltaKind, diff};
use crate::checkouts::observe::{ObservedCheckout, ObservedCheckouts, observe_checkouts};
use crate::checkouts::plan::{CheckoutPlan, OpKind, PlanOptions, PlannedOp, plan};
use crate::checkouts::preflight::{
    PreflightIssueKind, check_move_graph, find_unsafe_code_entry, validate_plan,
};
use crate::checkouts::script::emit_script;
use crate::checkouts::trust::{
    AntigravityTrustAdapter, ClaudeCodeTrustAdapter, CodexTrustAdapter, SystemTrustFs,
    TrustAdapterResult, TrustFs, TrustRegistry, TrustStatus, WorkspaceTrustAdapter,
};
use crate::environment::Environment;
use crate::system::{Completed, Failure, Fake, FakeFile, args as git_args};

fn fake_system() -> Fake {
    let mut env = Environment::default();
    env.0.insert("HOME".to_owned(), "/home/tester".to_owned());
    Fake::new("2026-12-15T12:00:00Z".parse().expect("time")).with_environment(env)
}

fn sample_entry(repo: &str) -> CatalogEntry {
    CatalogEntry {
        archived: false,
        checkout_policy: CheckoutPolicy::Present,
        clone_url: format!("git@github.com:nhooey/{repo}.git"),
        default_branch: "main".to_owned(),
        domain: vec![],
        fork: false,
        id: RepoId::new("github.com", "nhooey", repo),
        initiative: vec![],
        intended_visibility: None,
        moved_from: vec![],
        provenance: vec!["github/repos.nix".to_owned()],
        role: None,
        stack: vec![],
        topics: vec![],
        upstream: None,
        visibility: None,
    }
}

fn sample_observed(path: &str, origin: Option<&str>) -> ObservedCheckout {
    ObservedCheckout {
        path: PathBuf::from(path),
        git_dir: PathBuf::from(path).join(".git"),
        origin_url: origin.map(str::to_owned),
        parsed_origin: origin.and_then(parse_remote_url),
        head_commit: Some("0123456789abcdef0123456789abcdef01234567".to_owned()),
        head_branch: Some("main".to_owned()),
        dirty: false,
        untracked: false,
        unpushed_commits: 0,
        stash_count: 0,
        worktrees: vec![],
        active_locks: vec![],
        core_hooks_path: None,
        has_idea_dir: false,
        has_direnv_dir: false,
        has_envrc: false,
        volume: Some(1),
        in_canonical_root: path.starts_with("/home/tester/code/repos/"),
    }
}

#[test]
fn test_planner_orders_move_worktrees_before_repair_and_rewrites_cross_repo_hooks() {
    let mut hooks_repo = sample_entry("hooks-repo");
    hooks_repo.moved_from = vec![RepoId::new("github.com", "nhooey", "old-hooks")];
    let consumer = sample_entry("consumer");

    let catalog = Catalog {
        schema_version: 1,
        repositories: vec![hooks_repo, consumer],
    };

    let mut obs_hooks = sample_observed(
        "/legacy/old-hooks",
        Some("https://github.com/nhooey/old-hooks.git"),
    );
    obs_hooks.worktrees = vec![PathBuf::from("/legacy/old-hooks.worktrees/feat")];
    obs_hooks.has_idea_dir = true;
    obs_hooks.has_direnv_dir = true;
    obs_hooks.has_envrc = true;

    let mut obs_consumer = sample_observed(
        "/home/tester/code/repos/github.com/nhooey/consumer",
        Some("git@github.com:nhooey/consumer.git"),
    );
    obs_consumer.core_hooks_path = Some(PathBuf::from("/legacy/old-hooks/scripts/hooks"));

    let observed = ObservedCheckouts {
        canonical_root: PathBuf::from("/home/tester/code/repos"),
        workspaces_root: Some(PathBuf::from("/home/tester/code/workspaces")),
        legacy_roots: vec![PathBuf::from("/legacy")],
        canonical_root_volume: Some(1),
        checkouts: vec![obs_hooks, obs_consumer],
    };

    let diff_res = diff(&catalog, &observed);
    assert!(diff_res.conflicts.is_empty());
    let planned = plan(&diff_res, &observed, &PlanOptions::default());

    let pos = |prefix: &str| {
        planned
            .operations
            .iter()
            .position(|op| op.id.starts_with(prefix))
            .unwrap_or_else(|| panic!("missing op starting with {prefix}"))
    };
    assert!(pos("move:") < pos("move-worktrees:"));
    assert!(pos("move-worktrees:") < pos("repair-worktrees:"));
    assert!(pos("move:") < pos("quarantine:"));
    assert!(pos("move:") < pos("compat-symlink:"));
    assert!(pos("move:") < pos("set-origin:"));
    assert!(pos("move:") < pos("rewrite-hooks:"));
    assert!(pos("move:") < pos("trust:"));

    let move_wt = planned
        .operations
        .iter()
        .find_map(|op| match &op.kind {
            OpKind::MoveWorktrees {
                source,
                destination,
                ..
            } => Some((source.clone(), destination.clone())),
            _ => None,
        })
        .expect("move-worktrees op");
    assert_eq!(
        move_wt,
        (
            PathBuf::from("/legacy/old-hooks.worktrees"),
            PathBuf::from("/home/tester/code/workspaces/github.com/nhooey/hooks-repo"),
        )
    );

    let repair_wt = planned
        .operations
        .iter()
        .find_map(|op| match &op.kind {
            OpKind::RepairWorktrees { worktree_paths, .. } => Some(worktree_paths.clone()),
            _ => None,
        })
        .expect("repair-worktrees op");
    assert_eq!(
        repair_wt,
        vec![PathBuf::from(
            "/home/tester/code/workspaces/github.com/nhooey/hooks-repo/feat"
        )]
    );

    let trust_paths = planned
        .operations
        .iter()
        .find_map(|op| match &op.kind {
            OpKind::RegisterWorkspaceTrust {
                checkout_path,
                worktrees_path,
                workspace_paths,
                ..
            } => Some((
                checkout_path.clone(),
                worktrees_path.clone(),
                workspace_paths.clone(),
            )),
            _ => None,
        })
        .expect("trust op");
    assert_eq!(
        trust_paths,
        (
            PathBuf::from("/home/tester/code/repos/github.com/nhooey/hooks-repo"),
            PathBuf::from("/home/tester/code/workspaces/github.com/nhooey/hooks-repo"),
            vec![PathBuf::from(
                "/home/tester/code/workspaces/github.com/nhooey/hooks-repo/feat"
            )],
        )
    );

    let rewrite = planned
        .operations
        .iter()
        .find_map(|op| match &op.kind {
            OpKind::RewriteHooksPath { new_path, .. } => Some(new_path.clone()),
            _ => None,
        })
        .expect("rewrite-hooks op");
    assert_eq!(
        rewrite,
        PathBuf::from("/home/tester/code/repos/github.com/nhooey/hooks-repo/scripts/hooks")
    );

    let script = emit_script(&planned);
    assert!(script.contains("--dry-run"));
    assert!(script.contains("worktree repair"));
    assert!(!script.contains("worktree prune"));
    assert!(script.contains(".idea.pre-move"));
    assert!(script.contains(".direnv.pre-move"));
    assert!(script.contains("ln -s"));
    assert!(script.contains("core.hooksPath"));
}

#[test]
fn test_preflight_rejects_move_chains_cycles_and_collisions() {
    let plan_chain = CheckoutPlan {
        operations: vec![
            PlannedOp {
                id: "move:a".to_owned(),
                depends_on: vec![],
                repo_id: None,
                kind: OpKind::MoveCheckout {
                    id: RepoId::new("github", "nhooey", "a"),
                    source: PathBuf::from("/git/a"),
                    destination: PathBuf::from("/git/b"),
                    case_only_temp: None,
                },
                preconditions: vec![],
                postconditions: vec![],
            },
            PlannedOp {
                id: "move:b".to_owned(),
                depends_on: vec![],
                repo_id: None,
                kind: OpKind::MoveCheckout {
                    id: RepoId::new("github", "nhooey", "b"),
                    source: PathBuf::from("/git/b"),
                    destination: PathBuf::from("/git/a"),
                    case_only_temp: None,
                },
                preconditions: vec![],
                postconditions: vec![],
            },
        ],
        skipped_conflicts: 0,
    };
    let issues = check_move_graph(&plan_chain);
    assert!(
        issues
            .iter()
            .any(|i| i.kind == PreflightIssueKind::MoveChainOrCycle)
    );

    let plan_collision = CheckoutPlan {
        operations: vec![
            PlannedOp {
                id: "move:x".to_owned(),
                depends_on: vec![],
                repo_id: None,
                kind: OpKind::MoveCheckout {
                    id: RepoId::new("github", "nhooey", "x"),
                    source: PathBuf::from("/legacy/x1"),
                    destination: PathBuf::from("/git/same"),
                    case_only_temp: None,
                },
                preconditions: vec![],
                postconditions: vec![],
            },
            PlannedOp {
                id: "move:y".to_owned(),
                depends_on: vec![],
                repo_id: None,
                kind: OpKind::MoveCheckout {
                    id: RepoId::new("github", "nhooey", "y"),
                    source: PathBuf::from("/legacy/x2"),
                    destination: PathBuf::from("/git/same"),
                    case_only_temp: None,
                },
                preconditions: vec![],
                postconditions: vec![],
            },
        ],
        skipped_conflicts: 0,
    };
    let collision_issues = check_move_graph(&plan_collision);
    assert!(
        collision_issues
            .iter()
            .any(|i| i.kind == PreflightIssueKind::DestinationCollision)
    );
}

#[test]
fn test_preflight_rejects_active_git_locks_and_unsafe_code_dir() {
    let mut system = fake_system()
        .with_file("/legacy/app/.git/index.lock", b"locked")
        .with_file("/legacy/app/.git/refs/heads/main.lock", b"locked")
        .with_file("/home/tester/code/views/stray.txt", b"do not delete");
    system
        .files
        .insert(PathBuf::from("/legacy/app"), FakeFile::Dir);

    let obs = ObservedCheckouts {
        canonical_root: PathBuf::from("/home/tester/code/repos"),
        workspaces_root: Some(PathBuf::from("/home/tester/code/workspaces")),
        legacy_roots: vec![PathBuf::from("/legacy")],
        canonical_root_volume: Some(1),
        checkouts: vec![sample_observed(
            "/legacy/app",
            Some("git@github.com:nhooey/app.git"),
        )],
    };
    let catalog = Catalog {
        schema_version: 1,
        repositories: vec![sample_entry("app")],
    };
    let diff_res = diff(&catalog, &obs);
    assert_eq!(diff_res.deltas[0].kind, DeltaKind::Misplaced);
    let planned = plan(
        &diff_res,
        &obs,
        &PlanOptions {
            code_symlink: Some(PathBuf::from("/home/tester/code/views")),
            code_target: Some(PathBuf::from("/nix/store/fake-code-views")),
            ..PlanOptions::default()
        },
    );

    let report = validate_plan(&system, &planned, &obs).expect("preflight");
    assert!(!report.ok);
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.kind == PreflightIssueKind::ActiveGitLocks)
    );
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.kind == PreflightIssueKind::UnsafeCodeDir)
    );

    // Passing ~/code (ancestor of ~/code/repos and ~/code/workspaces) to
    // --code-symlink must be rejected even when ~/code does not exist yet.
    let empty_code_system = fake_system();
    let bad_root_plan = plan(
        &diff_res,
        &obs,
        &PlanOptions {
            code_symlink: Some(PathBuf::from("/home/tester/code")),
            code_target: Some(PathBuf::from("/nix/store/fake-code-views")),
            ..PlanOptions::default()
        },
    );
    let bad_root_report =
        validate_plan(&empty_code_system, &bad_root_plan, &obs).expect("preflight");
    assert!(
        bad_root_report
            .issues
            .iter()
            .any(|i| i.kind == PreflightIssueKind::UnsafeCodeDir),
        "swapping ~/code must be rejected when ~/code/repos lives beneath it"
    );

    // A ~/code/views dir containing only symlinks and `.DS_Store` is safe.
    let safe_system = fake_system()
        .with_link(
            "/home/tester/code/views/by-owner/app",
            "/home/tester/code/repos/github/nhooey/app",
        )
        .with_file("/home/tester/code/views/.DS_Store", b"");
    assert_eq!(
        find_unsafe_code_entry(&safe_system, &PathBuf::from("/home/tester/code/views"))
            .expect("check"),
        None
    );
}

fn stub_clean_repo(system: &mut Fake, path: &str, origin: &str) {
    let dir = PathBuf::from(path);
    system.files.insert(dir.join(".git"), FakeFile::Dir);
    let ok = |stdout: &str| Completed {
        code: 0,
        stdout: stdout.as_bytes().to_vec(),
        stderr: String::new(),
    };
    let miss = Completed {
        code: 1,
        stdout: vec![],
        stderr: String::new(),
    };
    for (argv, answer) in [
        (
            vec!["config", "--local", "--get", "remote.origin.url"],
            ok(origin),
        ),
        (
            vec!["rev-parse", "--verify", "--quiet", "HEAD"],
            ok("0123456789abcdef0123456789abcdef01234567\n"),
        ),
        (
            vec!["symbolic-ref", "--quiet", "--short", "HEAD"],
            ok("main\n"),
        ),
        (vec!["status", "--porcelain=v1"], ok("")),
        (
            vec!["rev-list", "--branches", "--not", "--remotes", "--count"],
            ok("0\n"),
        ),
        (vec!["stash", "list"], ok("")),
        (
            vec!["worktree", "list", "--porcelain"],
            ok(&format!("worktree {path}\n")),
        ),
        (vec!["config", "--local", "--get", "core.hooksPath"], miss),
    ] {
        system.git.insert((dir.clone(), git_args(argv)), answer);
    }
}

#[test]
fn test_observe_skips_workspaces_root_and_legacy_worktrees() {
    let mut system = fake_system();
    stub_clean_repo(
        &mut system,
        "/home/tester/code/repos/github/nhooey/app",
        "git@github.com:nhooey/app.git\n",
    );
    stub_clean_repo(
        &mut system,
        "/home/tester/git/github/nhooey/legacy-app",
        "git@github.com:nhooey/legacy-app.git\n",
    );
    // These live under --workspaces-root and legacy `.worktrees/` and have no
    // git stubs, proving `observe_checkouts` skips them without even running git.
    system.files.insert(
        PathBuf::from("/home/tester/code/workspaces/github/nhooey/app/feat/.git"),
        FakeFile::Dir,
    );
    system.files.insert(
        PathBuf::from("/home/tester/git/github/nhooey/legacy-app.worktrees/wt/.git"),
        FakeFile::Dir,
    );

    // Scanning /home/tester/code (parent of both repos and workspaces) must
    // still skip --workspaces-root.
    let observed = observe_checkouts(
        &system,
        &PathBuf::from("/home/tester/code"),
        Some(Path::new("/home/tester/code/workspaces")),
        &[PathBuf::from("/home/tester/git")],
    )
    .expect("observe");
    let paths: Vec<PathBuf> = observed.checkouts.into_iter().map(|c| c.path).collect();
    assert_eq!(
        paths,
        vec![
            PathBuf::from("/home/tester/code/repos/github/nhooey/app"),
            PathBuf::from("/home/tester/git/github/nhooey/legacy-app"),
        ]
    );
}

#[test]
fn test_builtin_workspace_trust_adapters_are_idempotent_and_skip_uninstalled() {
    let mut system = fake_system()
        .with_file(
            "/home/tester/.gemini/antigravity-cli/settings.json",
            br#"{"theme":"dark","trustedWorkspaces":["/existing"]}"#,
        )
        .with_file(
            "/home/tester/.claude.json",
            br#"{"projects":{"/existing":{"hasTrustDialogAccepted":true,"other":1}}}"#,
        )
        .with_file(
            "/home/tester/.codex/config.toml",
            b"model = \"o3\"\n\n[projects.\"/existing\"]\ntrust_level = \"trusted\"\n",
        );

    let paths = vec![
        PathBuf::from("/home/tester/code/repos/github/nhooey/app"),
        PathBuf::from("/home/tester/code/workspaces/github/nhooey/app"),
    ];
    let registry = TrustRegistry::default_adapters();

    // First run updates all three installed harnesses.
    let first = {
        let mut fs = SystemTrustFs::new(&mut system);
        registry.reconcile(&mut fs, &paths).expect("reconcile 1")
    };
    assert_eq!(first.len(), 3);
    assert!(first.iter().all(|r| r.status == TrustStatus::Updated));

    // Second run is a clean idempotent no-op.
    let second = {
        let mut fs = SystemTrustFs::new(&mut system);
        registry.reconcile(&mut fs, &paths).expect("reconcile 2")
    };
    assert!(
        second
            .iter()
            .all(|r| r.status == TrustStatus::AlreadyTrusted)
    );

    // Verify existing settings were preserved.
    let agy = String::from_utf8(
        system
            .files
            .get(&PathBuf::from(
                "/home/tester/.gemini/antigravity-cli/settings.json",
            ))
            .and_then(|f| match f {
                FakeFile::File { bytes, .. } => Some(bytes.clone()),
                _ => None,
            })
            .expect("agy settings"),
    )
    .expect("utf8");
    assert!(agy.contains("\"theme\": \"dark\""));
    assert!(agy.contains("/home/tester/code/repos/github/nhooey/app"));
    assert!(agy.contains("/home/tester/code/workspaces/github/nhooey/app"));

    let claude = String::from_utf8(
        system
            .files
            .get(&PathBuf::from("/home/tester/.claude.json"))
            .and_then(|f| match f {
                FakeFile::File { bytes, .. } => Some(bytes.clone()),
                _ => None,
            })
            .expect("claude settings"),
    )
    .expect("utf8");
    assert!(claude.contains("\"other\": 1"));
    assert!(claude.contains("/home/tester/code/repos/github/nhooey/app"));
    assert!(claude.contains("/home/tester/code/workspaces/github/nhooey/app"));

    let codex = String::from_utf8(
        system
            .files
            .get(&PathBuf::from("/home/tester/.codex/config.toml"))
            .and_then(|f| match f {
                FakeFile::File { bytes, .. } => Some(bytes.clone()),
                _ => None,
            })
            .expect("codex settings"),
    )
    .expect("utf8");
    assert!(codex.contains("model = \"o3\""));
    assert!(codex.contains("[projects.\"/home/tester/code/repos/github/nhooey/app\"]"));
    assert!(codex.contains("[projects.\"/home/tester/code/workspaces/github/nhooey/app\"]"));
    assert!(codex.contains("trust_level = \"trusted\""));

    // Uninstalled harnesses skip cleanly.
    let mut empty_home = fake_system();
    let skipped = {
        let mut fs = SystemTrustFs::new(&mut empty_home);
        registry.reconcile(&mut fs, &paths).expect("skip")
    };
    assert!(
        skipped
            .iter()
            .all(|r| r.status == TrustStatus::SkippedNotInstalled)
    );
    assert!(empty_home.acts.is_empty());

    // Sanity-check individual adapter names.
    assert_eq!(AntigravityTrustAdapter::new().name(), "antigravity");
    assert_eq!(ClaudeCodeTrustAdapter::new().name(), "claude-code");
    assert_eq!(CodexTrustAdapter::new().name(), "codex");
}

#[test]
fn test_register_if_parent_trusted_gates_on_parent_and_preserves_claude_state() {
    let parent = PathBuf::from("/home/tester/code/repos/github.com/example-org/app");
    let worktree =
        PathBuf::from("/home/tester/code/workspaces/github.com/example-org/app/feat--trust");
    let fork_parent = PathBuf::from("/home/tester/code/repos/github.com/example-org/some-fork");
    let fork_wt =
        PathBuf::from("/home/tester/code/workspaces/github.com/example-org/some-fork/feat--x");

    let mut system = fake_system()
        .with_file(
            "/home/tester/.gemini/antigravity-cli/settings.json",
            br#"{"theme":"dark","trustedWorkspaces":["/home/tester/code/repos/github.com/example-org/app"]}"#,
        )
        .with_file(
            "/home/tester/.claude.json",
            br#"{"numStartups":9,"projects":{"/home/tester/code/repos/github.com/example-org/some-fork":{"hasTrustDialogAccepted":false},"\/home\/tester\/code\/workspaces\/github.com\/example-org\/app\/feat--trust":{"allowedTools":["Read"],"hasTrustDialogAccepted":false}}}"#,
        )
        .with_file(
            "/home/tester/.codex/config.toml",
            b"model = \"o3\"\n",
        );

    let registry = TrustRegistry::default_adapters();

    // 1. Untrusted fork parent: must NOT register worktree in any harness.
    let fork_res = {
        let mut fs = SystemTrustFs::new(&mut system);
        registry
            .register_if_parent_trusted(&mut fs, std::slice::from_ref(&fork_parent), &fork_wt)
            .expect("fork check")
    };
    assert_eq!(fork_res, None);
    assert!(system.acts.is_empty());

    // 2. Trusted parent (in Antigravity): registers exact worktree across all
    //    installed harnesses while preserving top-level keys and existing fields.
    let trusted_res = {
        let mut fs = SystemTrustFs::new(&mut system);
        registry
            .register_if_parent_trusted(&mut fs, std::slice::from_ref(&parent), &worktree)
            .expect("trusted parent")
            .expect("should register")
    };
    assert_eq!(trusted_res.len(), 3);
    assert!(trusted_res.iter().all(|r| r.status == TrustStatus::Updated));

    let agy_bytes = match system
        .files
        .get(&PathBuf::from(
            "/home/tester/.gemini/antigravity-cli/settings.json",
        ))
        .expect("agy")
    {
        FakeFile::File { bytes, .. } => bytes.clone(),
        _ => panic!("expected file"),
    };
    let agy_json: serde_json::Value = serde_json::from_slice(&agy_bytes).expect("agy json");
    assert_eq!(agy_json["theme"], "dark");
    assert_eq!(
        agy_json["trustedWorkspaces"],
        serde_json::json!([parent.to_string_lossy(), worktree.to_string_lossy()])
    );

    let claude_bytes = match system
        .files
        .get(&PathBuf::from("/home/tester/.claude.json"))
        .expect("claude")
    {
        FakeFile::File { bytes, .. } => bytes.clone(),
        _ => panic!("expected file"),
    };
    let claude_json: serde_json::Value =
        serde_json::from_slice(&claude_bytes).expect("claude json");
    assert_eq!(claude_json["numStartups"], 9);
    let wt_entry = &claude_json["projects"][worktree.to_string_lossy().as_ref()];
    assert_eq!(wt_entry["hasTrustDialogAccepted"], true);
    assert_eq!(wt_entry["allowedTools"], serde_json::json!(["Read"]));
    assert_eq!(
        claude_json["projects"][fork_parent.to_string_lossy().as_ref()]["hasTrustDialogAccepted"],
        false
    );

    // 3. Re-running is an idempotent no-op with zero additional file writes.
    let acts_before = system.acts.len();
    let again = {
        let mut fs = SystemTrustFs::new(&mut system);
        registry
            .register_if_parent_trusted(&mut fs, std::slice::from_ref(&parent), &worktree)
            .expect("again")
            .expect("parent still trusted")
    };
    assert!(
        again
            .iter()
            .all(|r| r.status == TrustStatus::AlreadyTrusted)
    );
    assert_eq!(system.acts.len(), acts_before);

    // 4. Claude Code adapter is a strict no-op when ~/.claude.json is absent,
    //    even if ~/.claude directory exists.
    let mut no_claude_json = fake_system().with_file(
        "/home/tester/.gemini/antigravity-cli/settings.json",
        br#"{"trustedWorkspaces":["/home/tester/code/repos/github.com/example-org/app"]}"#,
    );
    no_claude_json
        .files
        .insert(PathBuf::from("/home/tester/.claude"), FakeFile::Dir);
    let res = {
        let mut fs = SystemTrustFs::new(&mut no_claude_json);
        registry
            .register_if_parent_trusted(&mut fs, std::slice::from_ref(&parent), &worktree)
            .expect("no claude json")
            .expect("agy trusts parent")
    };
    assert_eq!(res[0].status, TrustStatus::Updated);
    assert_eq!(res[1].adapter, "claude-code");
    assert_eq!(res[1].status, TrustStatus::SkippedNotInstalled);
    assert!(
        !no_claude_json
            .files
            .contains_key(&PathBuf::from("/home/tester/.claude.json"))
    );
}

#[test]
fn test_trust_adapters_injectable_paths_and_exact_worktree_pruning() {
    let custom_agy = PathBuf::from("/tmp/custom-trust/agy-settings.json");
    let custom_claude = PathBuf::from("/tmp/custom-trust/claude.json");
    let custom_codex = PathBuf::from("/tmp/custom-trust/codex.toml");

    let parent = PathBuf::from("/code/repos/github.com/example-org/app");
    let swept = PathBuf::from("/code/workspaces/github.com/example-org/app/swept-wt");
    let active = PathBuf::from("/code/workspaces/github.com/example-org/app/active-wt");
    let custom_codex_wt = PathBuf::from("/code/workspaces/github.com/example-org/app/extra-wt");

    let mut system = fake_system()
        .with_file(
            &custom_agy,
            serde_json::to_vec(&serde_json::json!({
                "theme": "light",
                "trustedWorkspaces": [
                    parent.to_string_lossy(),
                    swept.to_string_lossy(),
                    active.to_string_lossy(),
                ]
            }))
            .expect("agy json"),
        )
        .with_file(
            &custom_claude,
            serde_json::to_vec(&serde_json::json!({
                "numStartups": 4,
                "projects": {
                    parent.to_string_lossy().into_owned(): {
                        "hasTrustDialogAccepted": true,
                        "allowedTools": ["Bash"]
                    },
                    swept.to_string_lossy().into_owned(): {
                        "hasTrustDialogAccepted": true
                    },
                    active.to_string_lossy().into_owned(): {
                        "hasTrustDialogAccepted": true
                    }
                }
            }))
            .expect("claude json"),
        )
        .with_file(
            &custom_codex,
            format!(
                "model = \"o3\"\n\n[projects.\"{}\"]\ntrust_level = \"trusted\"\n\n[projects.\"{}\"]\ntrust_level = \"trusted\"\n\n[projects.\"{}\"]\ntrust_level = \"trusted\"\napproval_policy = \"on-request\"\n\n[projects.\"{}\"]\ntrust_level = \"trusted\"\n",
                parent.display(),
                swept.display(),
                custom_codex_wt.display(),
                active.display()
            ),
        );

    let registry = TrustRegistry::new(vec![
        Box::new(AntigravityTrustAdapter::with_path(&custom_agy)),
        Box::new(ClaudeCodeTrustAdapter::with_path(&custom_claude)),
        Box::new(CodexTrustAdapter::with_path(&custom_codex)),
    ]);

    let pruned = {
        let mut fs = SystemTrustFs::new(&mut system);
        registry
            .prune(&mut fs, &[swept.clone(), custom_codex_wt.clone()])
            .expect("prune")
    };
    assert_eq!(pruned.len(), 3);
    assert!(pruned.iter().all(|r| r.status == TrustStatus::Updated));
    assert_eq!(pruned[0].paths_removed, vec![swept.clone()]);
    assert_eq!(pruned[1].paths_removed, vec![swept.clone()]);
    assert_eq!(
        pruned[2].paths_removed,
        vec![swept.clone(), custom_codex_wt.clone()]
    );

    // Antigravity: swept removed, parent + active + theme preserved.
    let agy_bytes = match system.files.get(&custom_agy).expect("agy") {
        FakeFile::File { bytes, .. } => bytes.clone(),
        _ => panic!("expected file"),
    };
    let agy_json: serde_json::Value = serde_json::from_slice(&agy_bytes).expect("agy json");
    assert_eq!(agy_json["theme"], "light");
    assert_eq!(
        agy_json["trustedWorkspaces"],
        serde_json::json!([parent.to_string_lossy(), active.to_string_lossy()])
    );

    // Claude Code: swept removed, parent (+ allowedTools) + active + numStartups preserved.
    let claude_bytes = match system.files.get(&custom_claude).expect("claude") {
        FakeFile::File { bytes, .. } => bytes.clone(),
        _ => panic!("expected file"),
    };
    let claude_json: serde_json::Value =
        serde_json::from_slice(&claude_bytes).expect("claude json");
    assert_eq!(claude_json["numStartups"], 4);
    let projects = claude_json["projects"].as_object().expect("projects");
    assert!(!projects.contains_key(swept.to_string_lossy().as_ref()));
    assert_eq!(
        projects[parent.to_string_lossy().as_ref()]["allowedTools"],
        serde_json::json!(["Bash"])
    );
    assert_eq!(
        projects[active.to_string_lossy().as_ref()]["hasTrustDialogAccepted"],
        true
    );

    // Codex: swept section removed completely; extra-wt keeps its unrelated key
    // without trust_level; parent + active + model preserved.
    let codex_text = match system.files.get(&custom_codex).expect("codex") {
        FakeFile::File { bytes, .. } => String::from_utf8(bytes.clone()).expect("utf8"),
        _ => panic!("expected file"),
    };
    assert!(codex_text.contains("model = \"o3\""));
    assert!(codex_text.contains(&format!("[projects.\"{}\"]", parent.display())));
    assert!(codex_text.contains(&format!("[projects.\"{}\"]", active.display())));
    assert!(!codex_text.contains(&format!("[projects.\"{}\"]", swept.display())));
    assert!(codex_text.contains(&format!(
        "[projects.\"{}\"]\napproval_policy = \"on-request\"",
        custom_codex_wt.display()
    )));

    // Second prune is a clean no-op with zero additional file writes.
    let acts_before = system.acts.len();
    let again = {
        let mut fs = SystemTrustFs::new(&mut system);
        registry.prune(&mut fs, &[swept]).expect("prune again")
    };
    assert!(again.iter().all(|r| r.status == TrustStatus::Unchanged));
    assert_eq!(system.acts.len(), acts_before);
}

/// Custom stub adapter verifying zero hardcoded harness logic in core.
struct StubTrustAdapter {
    name: &'static str,
    installed: bool,
    recorded: Rc<RefCell<Vec<PathBuf>>>,
}

impl WorkspaceTrustAdapter for StubTrustAdapter {
    fn name(&self) -> &str {
        self.name
    }

    fn is_installed(&self, _fs: &dyn TrustFs) -> Result<bool, Failure> {
        Ok(self.installed)
    }

    fn is_trusted(&self, _fs: &dyn TrustFs, paths: &[PathBuf]) -> Result<bool, Failure> {
        let recorded = self.recorded.borrow();
        Ok(paths.iter().all(|p| recorded.contains(p)))
    }

    fn register(
        &self,
        _fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<TrustAdapterResult, Failure> {
        let mut recorded = self.recorded.borrow_mut();
        let mut added = Vec::new();
        for p in paths {
            if !recorded.contains(p) {
                recorded.push(p.clone());
                added.push(p.clone());
            }
        }
        Ok(TrustAdapterResult {
            adapter: self.name.to_owned(),
            status: if added.is_empty() {
                TrustStatus::AlreadyTrusted
            } else {
                TrustStatus::Updated
            },
            paths_added: added,
            paths_removed: vec![],
        })
    }

    fn prune(
        &self,
        _fs: &mut dyn TrustFs,
        paths: &[PathBuf],
    ) -> Result<TrustAdapterResult, Failure> {
        let mut recorded = self.recorded.borrow_mut();
        let mut removed = Vec::new();
        recorded.retain(|entry| {
            if paths.contains(entry) {
                removed.push(entry.clone());
                false
            } else {
                true
            }
        });
        Ok(TrustAdapterResult {
            adapter: self.name.to_owned(),
            status: if removed.is_empty() {
                TrustStatus::Unchanged
            } else {
                TrustStatus::Updated
            },
            paths_added: vec![],
            paths_removed: removed,
        })
    }
}

#[test]
fn test_extensible_trust_registry_with_stub_adapters() {
    let installed_rec = Rc::new(RefCell::new(Vec::new()));
    let uninstalled_rec = Rc::new(RefCell::new(Vec::new()));

    let registry = TrustRegistry::new(vec![
        Box::new(StubTrustAdapter {
            name: "opencode-stub",
            installed: true,
            recorded: Rc::clone(&installed_rec),
        }),
        Box::new(StubTrustAdapter {
            name: "future-harness-stub",
            installed: false,
            recorded: Rc::clone(&uninstalled_rec),
        }),
    ]);

    let mut system = fake_system();
    let paths = vec![PathBuf::from("/git/github/nhooey/demo")];
    let first = {
        let mut fs = SystemTrustFs::new(&mut system);
        registry.reconcile(&mut fs, &paths).expect("first")
    };
    assert_eq!(first[0].adapter, "opencode-stub");
    assert_eq!(first[0].status, TrustStatus::Updated);
    assert_eq!(first[1].adapter, "future-harness-stub");
    assert_eq!(first[1].status, TrustStatus::SkippedNotInstalled);
    assert!(uninstalled_rec.borrow().is_empty());

    let second = {
        let mut fs = SystemTrustFs::new(&mut system);
        registry.reconcile(&mut fs, &paths).expect("second")
    };
    assert_eq!(second[0].status, TrustStatus::AlreadyTrusted);
}

#[test]
fn test_planner_relocates_all_four_worktree_layouts_and_local_promotion_and_case_only() {
    // 1. All 4 worktree layouts on one misplaced repo.
    let catalog = Catalog {
        schema_version: 1,
        repositories: vec![sample_entry("multi")],
    };
    let mut obs_multi = sample_observed("/legacy/multi", Some("git@github.com:nhooey/multi.git"));
    obs_multi.worktrees = vec![
        PathBuf::from("/legacy/multi.worktrees/sibling-wt"),
        PathBuf::from("/legacy/multi/.worktrees/in-repo-wt"),
        PathBuf::from("/legacy/multi/.claude/worktrees/claude-wt"),
        PathBuf::from("/home/tester/.gemini/antigravity-cli/worktrees/multi/agy-wt"),
    ];
    let observed = ObservedCheckouts {
        canonical_root: PathBuf::from("/home/tester/code/repos"),
        workspaces_root: Some(PathBuf::from("/home/tester/code/workspaces")),
        legacy_roots: vec![PathBuf::from("/legacy")],
        canonical_root_volume: Some(1),
        checkouts: vec![obs_multi],
    };
    let diff_res = diff(&catalog, &observed);
    let planned = plan(&diff_res, &observed, &PlanOptions::default());

    let move_wt_dests: Vec<PathBuf> = planned
        .operations
        .iter()
        .filter_map(|op| match &op.kind {
            OpKind::MoveWorktrees { destination, .. } => Some(destination.clone()),
            _ => None,
        })
        .collect();
    for slug in ["sibling-wt", "in-repo-wt", "claude-wt", "agy-wt"] {
        assert!(
            move_wt_dests.contains(&PathBuf::from(format!(
                "/home/tester/code/workspaces/github.com/nhooey/multi/{slug}"
            ))),
            "missing relocated worktree {slug} in {move_wt_dests:?}"
        );
    }

    let repair_paths = planned
        .operations
        .iter()
        .find_map(|op| match &op.kind {
            OpKind::RepairWorktrees { worktree_paths, .. } => Some(worktree_paths.clone()),
            _ => None,
        })
        .expect("repair op");
    assert_eq!(repair_paths.len(), 4);

    // 2. Promotion from `local/nhooey/proto` -> `github.com/nhooey/proto` relocates `workspaces/local/...`.
    let mut promoted = sample_entry("proto");
    promoted.moved_from = vec![RepoId::new("local", "nhooey", "proto")];
    let mut obs_local = sample_observed("/home/tester/code/repos/local/nhooey/proto", None);
    obs_local.worktrees = vec![PathBuf::from(
        "/home/tester/code/workspaces/local/nhooey/proto/wip",
    )];
    let obs_promo = ObservedCheckouts {
        canonical_root: PathBuf::from("/home/tester/code/repos"),
        workspaces_root: Some(PathBuf::from("/home/tester/code/workspaces")),
        legacy_roots: vec![],
        canonical_root_volume: Some(1),
        checkouts: vec![obs_local],
    };
    let promo_plan = plan(
        &diff(
            &Catalog {
                schema_version: 1,
                repositories: vec![promoted],
            },
            &obs_promo,
        ),
        &obs_promo,
        &PlanOptions::default(),
    );
    assert!(promo_plan.operations.iter().any(|op| matches!(
        &op.kind,
        OpKind::MoveWorktrees { source, destination, .. }
            if source == Path::new("/home/tester/code/workspaces/local/nhooey/proto")
                && destination == Path::new("/home/tester/code/workspaces/github.com/nhooey/proto")
    )));

    // 3. Case-only APFS rename mirrors two-step temp rename in `workspaces/` as well as `repos/`.
    let case_catalog = Catalog {
        schema_version: 1,
        repositories: vec![sample_entry("myrepo")],
    };
    let mut obs_case = sample_observed(
        "/home/tester/code/repos/github.com/nhooey/MyRepo",
        Some("git@github.com:nhooey/myrepo.git"),
    );
    obs_case.worktrees = vec![PathBuf::from(
        "/home/tester/code/workspaces/github.com/nhooey/MyRepo/feat",
    )];
    let obs_case_snap = ObservedCheckouts {
        canonical_root: PathBuf::from("/home/tester/code/repos"),
        workspaces_root: Some(PathBuf::from("/home/tester/code/workspaces")),
        legacy_roots: vec![],
        canonical_root_volume: Some(1),
        checkouts: vec![obs_case],
    };
    let case_plan = plan(
        &diff(&case_catalog, &obs_case_snap),
        &obs_case_snap,
        &PlanOptions::default(),
    );
    assert!(case_plan.operations.iter().any(|op| matches!(
        &op.kind,
        OpKind::MoveCheckout {
            case_only_temp: Some(_),
            ..
        }
    )));
    assert!(case_plan.operations.iter().any(|op| matches!(
        &op.kind,
        OpKind::MoveWorktrees {
            case_only_temp: Some(_),
            ..
        }
    )));

    // 4. `--only-missing` skips misplaced repos and only plans clone + trust for missing ones.
    let mixed_catalog = Catalog {
        schema_version: 1,
        repositories: vec![sample_entry("multi"), sample_entry("fresh")],
    };
    let mixed_diff = diff(&mixed_catalog, &observed);
    let only_missing_plan = plan(
        &mixed_diff,
        &observed,
        &PlanOptions {
            only_missing: true,
            ..PlanOptions::default()
        },
    );
    assert!(only_missing_plan.operations.iter().all(|op| matches!(
        op.kind,
        OpKind::Clone { .. } | OpKind::RegisterWorkspaceTrust { .. }
    )));
    assert_eq!(only_missing_plan.operations.len(), 2);
}

#[test]
fn test_planner_excludes_forks_from_workspace_trust_and_direnv_allow() {
    let owned_missing = sample_entry("owned-missing");
    let mut fork_missing = sample_entry("fork-missing");
    fork_missing.fork = true;
    let owned_misplaced = sample_entry("owned-misplaced");
    let mut fork_misplaced = sample_entry("fork-misplaced");
    fork_misplaced.fork = true;

    let catalog = Catalog {
        schema_version: 1,
        repositories: vec![owned_missing, fork_missing, owned_misplaced, fork_misplaced],
    };

    let mut obs_owned = sample_observed(
        "/legacy/owned-misplaced",
        Some("git@github.com:nhooey/owned-misplaced.git"),
    );
    obs_owned.has_direnv_dir = true;
    obs_owned.has_envrc = true;

    let mut obs_fork = sample_observed(
        "/legacy/fork-misplaced",
        Some("git@github.com:nhooey/fork-misplaced.git"),
    );
    obs_fork.has_direnv_dir = true;
    obs_fork.has_envrc = true;

    let observed = ObservedCheckouts {
        canonical_root: PathBuf::from("/home/tester/code/repos"),
        workspaces_root: Some(PathBuf::from("/home/tester/code/workspaces")),
        legacy_roots: vec![PathBuf::from("/legacy")],
        canonical_root_volume: Some(1),
        checkouts: vec![obs_owned, obs_fork],
    };

    let diff_res = diff(&catalog, &observed);
    assert!(diff_res.conflicts.is_empty());
    let planned = plan(&diff_res, &observed, &PlanOptions::default());

    let trust_ops: Vec<_> = planned
        .operations
        .iter()
        .filter_map(|op| match &op.kind {
            OpKind::RegisterWorkspaceTrust {
                id,
                checkout_path,
                worktrees_path,
                ..
            } => Some((
                id.repo.as_str(),
                checkout_path.as_path(),
                worktrees_path.as_path(),
            )),
            _ => None,
        })
        .collect();

    assert_eq!(
        trust_ops,
        vec![
            (
                "owned-misplaced",
                Path::new("/home/tester/code/repos/github.com/nhooey/owned-misplaced"),
                Path::new("/home/tester/code/workspaces/github.com/nhooey/owned-misplaced"),
            ),
            (
                "owned-missing",
                Path::new("/home/tester/code/repos/github.com/nhooey/owned-missing"),
                Path::new("/home/tester/code/workspaces/github.com/nhooey/owned-missing"),
            ),
        ]
    );

    // Forks are still cloned/moved, but never trusted or auto-allowed via direnv.
    assert!(planned.operations.iter().any(|op| matches!(
        &op.kind,
        OpKind::Clone { id, .. } if id.repo == "fork-missing"
    )));
    assert!(planned.operations.iter().any(|op| matches!(
        &op.kind,
        OpKind::MoveCheckout { id, .. } if id.repo == "fork-misplaced"
    )));

    let quarantine_envrc: Vec<_> = planned
        .operations
        .iter()
        .filter_map(|op| match &op.kind {
            OpKind::QuarantineLocalState { id, has_envrc, .. } => {
                Some((id.repo.as_str(), *has_envrc))
            }
            _ => None,
        })
        .collect();
    assert_eq!(
        quarantine_envrc,
        vec![("fork-misplaced", false), ("owned-misplaced", true)]
    );

    let script = emit_script(&planned);
    assert!(
        script.contains("direnv allow /home/tester/code/repos/github.com/nhooey/owned-misplaced")
    );
    assert!(
        !script.contains("direnv allow /home/tester/code/repos/github.com/nhooey/fork-misplaced")
    );
}

#[test]
fn test_local_forge_entries_never_drift_remotes_or_emit_clone_ops() {
    let local_entry = |repo: &str, policy: CheckoutPolicy, archived: bool| CatalogEntry {
        archived,
        checkout_policy: policy,
        clone_url: format!("local:alice/{repo}"),
        default_branch: "main".to_owned(),
        domain: vec!["personal".to_owned()],
        fork: false,
        id: RepoId::new("local", "alice", repo),
        initiative: vec![],
        intended_visibility: Some(Visibility::Private),
        moved_from: vec![],
        provenance: vec!["local/repos.nix".to_owned()],
        role: Some(TaxonomyRole::Docs),
        stack: vec!["markdown".to_owned()],
        topics: vec![],
        upstream: None,
        visibility: Some(Visibility::Private),
    };

    let mut moved_local = local_entry("local-moved", CheckoutPolicy::Present, false);
    moved_local.moved_from = vec![RepoId::new("local", "alice", "old-local")];

    let catalog = Catalog {
        schema_version: 1,
        repositories: vec![
            local_entry("local-ok", CheckoutPolicy::Present, false),
            moved_local,
            local_entry("local-archived", CheckoutPolicy::Absent, true),
            local_entry("local-missing", CheckoutPolicy::Present, false),
            local_entry("local-optional", CheckoutPolicy::Optional, false),
        ],
    };

    let obs = ObservedCheckouts {
        canonical_root: PathBuf::from("/home/tester/code/repos"),
        workspaces_root: Some(PathBuf::from("/home/tester/code/workspaces")),
        legacy_roots: vec![],
        canonical_root_volume: Some(1),
        checkouts: vec![
            sample_observed("/home/tester/code/repos/local/alice/local-ok", None),
            sample_observed("/home/tester/code/repos/local/alice/old-local", None),
            sample_observed("/home/tester/code/repos/local/alice/local-archived", None),
        ],
    };

    let diff_res = diff(&catalog, &obs);
    let kinds: BTreeMap<&str, DeltaKind> = diff_res
        .deltas
        .iter()
        .filter_map(|d| d.id.as_ref().map(|id| (id.repo.as_str(), d.kind)))
        .collect();
    assert_eq!(kinds.get("local-ok"), Some(&DeltaKind::InSync));
    assert_eq!(kinds.get("local-moved"), Some(&DeltaKind::Misplaced));
    assert_eq!(
        kinds.get("local-archived"),
        Some(&DeltaKind::ArchivedPresent)
    );
    assert_eq!(kinds.get("local-optional"), Some(&DeltaKind::InSync));
    assert!(!kinds.contains_key("local-missing"));
    assert!(
        diff_res
            .deltas
            .iter()
            .all(|d| !d.needs_remote_update && d.desired_clone_url.is_none())
    );
    assert_eq!(diff_res.conflicts.len(), 1);
    assert!(matches!(
        &diff_res.conflicts[0],
        Conflict::MissingLocalCheckout { id, canonical_path }
            if id.repo == "local-missing"
                && canonical_path == Path::new("/home/tester/code/repos/local/alice/local-missing")
    ));

    let planned = plan(&diff_res, &obs, &PlanOptions::default());
    assert_eq!(planned.skipped_conflicts, 1);
    assert!(
        planned
            .operations
            .iter()
            .all(|op| !matches!(op.kind, OpKind::Clone { .. } | OpKind::SetOriginUrl { .. })),
        "local forge must never emit Clone or SetOriginUrl: {:?}",
        planned.operations
    );
    assert!(planned.operations.iter().any(|op| matches!(
        &op.kind,
        OpKind::MoveCheckout { id, .. } if id.repo == "local-moved"
    )));
    assert!(planned.operations.iter().any(|op| matches!(
        &op.kind,
        OpKind::ArchiveCheckout { id, .. } if id.repo == "local-archived"
    )));
}
