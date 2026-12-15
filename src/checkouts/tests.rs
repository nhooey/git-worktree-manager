use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;

use crate::checkouts::catalog::{Catalog, CatalogEntry, CheckoutPolicy, RepoId, parse_remote_url};
use crate::checkouts::diff::{DeltaKind, diff};
use crate::checkouts::observe::{ObservedCheckout, ObservedCheckouts};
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
use crate::system::{Failure, Fake, FakeFile};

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
        fork: false,
        id: RepoId::new("github", "nhooey", repo),
        moved_from: vec![],
        provenance: vec!["github/repos.nix".to_owned()],
        topics: vec![],
        upstream: None,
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
        in_canonical_root: path.starts_with("/git/"),
    }
}

#[test]
fn test_planner_orders_move_worktrees_before_repair_and_rewrites_cross_repo_hooks() {
    let mut hooks_repo = sample_entry("hooks-repo");
    hooks_repo.moved_from = vec![RepoId::new("github", "nhooey", "old-hooks")];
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
        "/git/github/nhooey/consumer",
        Some("git@github.com:nhooey/consumer.git"),
    );
    obs_consumer.core_hooks_path = Some(PathBuf::from("/legacy/old-hooks/scripts/hooks"));

    let observed = ObservedCheckouts {
        canonical_root: PathBuf::from("/git"),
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
        PathBuf::from("/git/github/nhooey/hooks-repo/scripts/hooks")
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
        .with_file("/home/tester/code/stray.txt", b"do not delete");
    system
        .files
        .insert(PathBuf::from("/legacy/app"), FakeFile::Dir);

    let obs = ObservedCheckouts {
        canonical_root: PathBuf::from("/git"),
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
            code_symlink: Some(PathBuf::from("/home/tester/code")),
            code_target: Some(PathBuf::from("/nix/store/fake-code-tree")),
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

    // A code dir containing only symlinks and `.DS_Store` is safe.
    let safe_system = fake_system()
        .with_link(
            "/home/tester/safe-code/by-owner/app",
            "/git/github/nhooey/app",
        )
        .with_file("/home/tester/safe-code/.DS_Store", b"");
    assert_eq!(
        find_unsafe_code_entry(&safe_system, &PathBuf::from("/home/tester/safe-code"))
            .expect("check"),
        None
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
        PathBuf::from("/git/github/nhooey/app"),
        PathBuf::from("/git/github/nhooey/app.worktrees"),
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
    assert!(agy.contains("/git/github/nhooey/app"));
    assert!(agy.contains("/git/github/nhooey/app.worktrees"));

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
    assert!(claude.contains("/git/github/nhooey/app"));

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
    assert!(codex.contains("[projects.\"/git/github/nhooey/app\"]"));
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
    assert_eq!(AntigravityTrustAdapter.name(), "antigravity");
    assert_eq!(ClaudeCodeTrustAdapter.name(), "claude-code");
    assert_eq!(CodexTrustAdapter.name(), "codex");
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
