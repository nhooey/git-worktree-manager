//! `preview`: build a throwaway chain of indexless merge commits on
//! `refs/heads/preview/<name>` without touching an index or worktree.

use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::Serialize;

static FETCH_SEQ: AtomicU64 = AtomicU64::new(0);

use crate::cli::{DefaultBranchArg, Format, FormatArg, RepositoryArg};
use crate::commands::new::default_path;
use crate::commands::{Status, append_event, print_json, resolve_who, warn_unreadable_backup};
use crate::locate::Reach;
use crate::lock;
use crate::model::Oid;
use crate::model::event::EventKind;
use crate::model::ids::CommandName;
use crate::model::report::SCHEMA;
use crate::read;
use crate::system::{Failure, System, args};
use crate::targets::{Source, Target, targets};

#[derive(clap::Args, Clone, Debug, PartialEq, Eq)]
pub struct Args {
    /// Preview name; writes `refs/heads/preview/<name>`
    #[arg(value_name = "name")]
    pub name: String,
    /// Base commit or ref to start merging from (default: origin/<default>)
    #[arg(long, value_name = "ref")]
    pub base: Option<String>,
    /// Pull request number to fetch as `refs/pull/<number>/head` from origin (repeatable)
    #[arg(long = "pull-request", value_name = "number")]
    pub pull_request: Vec<u64>,
    /// Additional refs to merge in order
    #[arg(value_name = "ref")]
    pub refs: Vec<String>,
    /// Add a locked worktree on `preview/<name>` after building the branch
    #[arg(long)]
    pub worktree: bool,
    /// Where to create the worktree with `--worktree` (default: <checkout>.worktrees/preview/<name>)
    #[arg(long, value_name = "dir")]
    pub path: Option<PathBuf>,
    /// Who holds the lock with `--worktree` (default: $WORKTREE_MANAGER_WHO, $WORKTREES_WHO, or $USER)
    #[arg(long, value_name = "text")]
    pub who: Option<String>,
    #[command(flatten)]
    pub repository: RepositoryArg,
    #[command(flatten)]
    pub default_branch: DefaultBranchArg,
    #[command(flatten)]
    pub format: FormatArg,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct MergeStep {
    pub head: String,
    pub oid: Oid,
    pub commit: Oid,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub schema: u32,
    pub command: CommandName,
    pub branch: String,
    pub base: String,
    pub base_oid: Oid,
    pub merges: Vec<MergeStep>,
    pub tip: Oid,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub worktree: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Validates `<name>` and returns the branch name `preview/<name>`.
pub fn preview_branch_name(name: &str) -> Result<String, Failure> {
    let stripped = name.strip_prefix("preview/").unwrap_or(name).trim();
    if stripped.is_empty()
        || stripped.starts_with('/')
        || stripped.ends_with('/')
        || stripped.contains("..")
        || stripped.contains("//")
        || stripped.chars().any(char::is_whitespace)
    {
        return Err(Failure::unreadable(format!(
            "invalid preview name: {name:?}"
        )));
    }
    Ok(format!("preview/{stripped}"))
}

/// Parses the tree OID from line 1 of a successful `git merge-tree --write-tree`
/// run.
pub fn parse_merge_tree_ok(stdout: &str) -> Result<Oid, Failure> {
    let first = stdout.lines().next().map(str::trim).unwrap_or("");
    Oid::from_hex(first).ok_or_else(|| {
        Failure::step_failed(format!(
            "git merge-tree returned an unexpected tree id: {first:?}"
        ))
    })
}

/// Parses conflicted file paths from a conflicting
/// `git merge-tree --write-tree --name-only` run.
///
/// With `--name-only`, git prints the tree OID on line 1, then one conflicted
/// path per line up to the first blank line, followed by human-readable
/// informational messages.
pub fn parse_merge_tree_conflicts(stdout: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for line in stdout.lines().skip(1) {
        if line.is_empty() {
            break;
        }
        let path = line.trim();
        if !path.is_empty() && !paths.iter().any(|existing| existing == path) {
            paths.push(path.to_owned());
        }
    }
    paths
}

/// Commit message for one merge step in the preview chain.
pub fn merge_message(head_label: &str, branch: &str) -> String {
    format!("Merge {head_label} into {branch}")
}

/// Formats a conflict message naming both refs and the conflicting paths.
pub fn format_conflict(left_label: &str, right_label: &str, paths: &[String]) -> String {
    if paths.is_empty() {
        format!("merge conflict between {left_label} and {right_label}")
    } else {
        format!(
            "merge conflict between {left_label} and {right_label}: {}",
            paths.join(", ")
        )
    }
}

fn resolve_commit(system: &impl System, repo: &std::path::Path, rev: &str) -> Result<Oid, Failure> {
    let spec = format!("{rev}^{{commit}}");
    let out = system.git(
        repo,
        &args([
            OsStr::new("rev-parse"),
            OsStr::new("--verify"),
            OsStr::new("--quiet"),
            OsStr::new(&spec),
        ]),
    )?;
    if !out.success() {
        return Err(Failure::step_failed(format!(
            "could not resolve commit {rev}: {}",
            out.stderr.trim()
        )));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let hex = stdout.trim();
    Oid::from_hex(hex).ok_or_else(|| {
        Failure::step_failed(format!(
            "git rev-parse returned an invalid commit id for {rev}: {hex:?}"
        ))
    })
}

pub fn run(args_in: &Args, system: &mut impl System) -> Result<Status, Failure> {
    if args_in.pull_request.is_empty() && args_in.refs.is_empty() {
        system.warn("preview requires at least one --pull-request or <ref>");
        return Ok(Status::Usage);
    }
    let branch = match preview_branch_name(&args_in.name) {
        Ok(branch) => branch,
        Err(failure) => {
            system.warn(&failure.detail);
            return Ok(Status::Usage);
        }
    };

    let source = match &args_in.repository.repository {
        Some(path) => Source::Repository(path),
        None => Source::Here,
    };
    let target = targets(
        system,
        source,
        args_in.default_branch.default_branch.as_deref(),
    )?
    .into_iter()
    .next()
    .ok_or_else(|| Failure::unreadable("no repository named"))?;
    let located = read::located(system, &target)?;
    let repo_folder = read::folder(system, &located.common_dir)?;
    let target = Target {
        path: repo_folder,
        reach: Reach::Here,
        ..target
    };
    let facts = read::repository(system, &target, false)?;
    warn_unreadable_backup(system, &facts);

    if let Some(wt) = facts
        .worktrees
        .iter()
        .find(|w| w.folder && w.branch.as_deref() == Some(branch.as_str()))
    {
        return Err(Failure::step_failed(format!(
            "refusing to update {branch}: branch is checked out in worktree {}",
            wt.path.display()
        )));
    }

    let base = match &args_in.base {
        Some(reference) => reference.clone(),
        None => facts
            .default
            .as_ref()
            .map(|default| format!("origin/{}", default.branch))
            .ok_or_else(|| {
                Failure::unreadable(
                    "no default branch is known; pass --base <ref> or --default-branch <branch>",
                )
            })?,
    };
    let base_oid = resolve_commit(system, &facts.path, &base)?;

    // Resolve every head in order: --pull-request numbers first (fetched from
    // origin), then positional <ref> arguments.
    let mut heads: Vec<(String, Oid)> =
        Vec::with_capacity(args_in.pull_request.len() + args_in.refs.len());
    let pid = system.pid();
    for number in &args_in.pull_request {
        let seq = FETCH_SEQ.fetch_add(1, Ordering::Relaxed);
        let temp_ref = format!("refs/git-worktree-manager/preview-fetch/{pid}-{seq}");
        let refspec = format!("+refs/pull/{number}/head:{temp_ref}");
        let fetched = system.git_act(
            &facts.path,
            &args([
                OsStr::new("fetch"),
                OsStr::new("--no-tags"),
                OsStr::new("--no-write-fetch-head"),
                OsStr::new("origin"),
                OsStr::new(&refspec),
            ]),
        )?;
        if !fetched.success() {
            return Err(Failure::step_failed(format!(
                "git fetch origin refs/pull/{number}/head exited {}: {}",
                fetched.code,
                fetched.stderr.trim()
            )));
        }
        let resolved = resolve_commit(system, &facts.path, &temp_ref);
        let _ = system.git_act(
            &facts.path,
            &args([
                OsStr::new("update-ref"),
                OsStr::new("-d"),
                OsStr::new(&temp_ref),
            ]),
        );
        let oid = resolved?;
        heads.push((format!("PR #{number}"), oid));
    }
    for reference in &args_in.refs {
        let oid = resolve_commit(system, &facts.path, reference)?;
        heads.push((reference.clone(), oid));
    }

    // Build the chain of merge commits without touching any index or worktree.
    let mut so_far = base_oid;
    let mut so_far_label = base.clone();
    let mut merges = Vec::with_capacity(heads.len());

    for (label, head_oid) in heads {
        let left_hex = so_far.to_string();
        let right_hex = head_oid.to_string();
        let merged = system.git_act(
            &facts.path,
            &args([
                OsStr::new("merge-tree"),
                OsStr::new("--write-tree"),
                OsStr::new("--name-only"),
                OsStr::new(&left_hex),
                OsStr::new(&right_hex),
            ]),
        )?;
        let merged_stdout = String::from_utf8_lossy(&merged.stdout);
        if !merged.success() {
            if merged.code == 1 {
                let paths = parse_merge_tree_conflicts(&merged_stdout);
                return Err(Failure::step_failed(format_conflict(
                    &so_far_label,
                    &label,
                    &paths,
                )));
            }
            return Err(Failure::step_failed(format!(
                "git merge-tree exited {}: {}",
                merged.code,
                merged.stderr.trim()
            )));
        }
        let tree_oid = parse_merge_tree_ok(&merged_stdout)?;
        let tree_hex = tree_oid.to_string();
        let message = merge_message(&label, &branch);
        let committed = system.git_act(
            &facts.path,
            &args([
                OsStr::new("commit-tree"),
                OsStr::new(&tree_hex),
                OsStr::new("-p"),
                OsStr::new(&left_hex),
                OsStr::new("-p"),
                OsStr::new(&right_hex),
                OsStr::new("-m"),
                OsStr::new(&message),
            ]),
        )?;
        if !committed.success() {
            return Err(Failure::step_failed(format!(
                "git commit-tree exited {}: {}",
                committed.code,
                committed.stderr.trim()
            )));
        }
        let commit_stdout = String::from_utf8_lossy(&committed.stdout);
        let commit_hex = commit_stdout.trim();
        let commit_oid = Oid::from_hex(commit_hex).ok_or_else(|| {
            Failure::step_failed(format!(
                "git commit-tree returned an invalid commit id: {commit_hex:?}"
            ))
        })?;
        so_far = commit_oid;
        so_far_label = format!("{so_far_label} + {label}");
        merges.push(MergeStep {
            head: label,
            oid: head_oid,
            commit: commit_oid,
        });
    }

    // Point refs/heads/preview/<name> at the final merge commit, replacing any
    // earlier preview of the same name.
    let full_ref = format!("refs/heads/{branch}");
    let tip_hex = so_far.to_string();
    let updated = system.git_act(
        &facts.path,
        &args([
            OsStr::new("update-ref"),
            OsStr::new(&full_ref),
            OsStr::new(&tip_hex),
        ]),
    )?;
    if !updated.success() {
        return Err(Failure::step_failed(format!(
            "git update-ref {full_ref} exited {}: {}",
            updated.code,
            updated.stderr.trim()
        )));
    }

    let (worktree, reason) = if args_in.worktree {
        let dir = match &args_in.path {
            Some(path) => path.clone(),
            None => default_path(&facts.path, &branch),
        };
        let who = resolve_who(args_in.who.as_deref(), system.environment());
        let lock_reason = lock::format_reason(&who, system.now());
        let added = system.git_act(
            &facts.path,
            &args([
                OsStr::new("worktree"),
                OsStr::new("add"),
                OsStr::new("--lock"),
                OsStr::new("--reason"),
                OsStr::new(&lock_reason),
                dir.as_os_str(),
                OsStr::new(&branch),
            ]),
        )?;
        if !added.success() {
            return Err(Failure::step_failed(format!(
                "git worktree add exited {}: {}",
                added.code,
                added.stderr.trim()
            )));
        }
        let worktree_path = system.real_path(&dir).unwrap_or(dir);
        append_event(
            system,
            &facts.common_dir,
            EventKind::WorktreeNew {
                worktree: worktree_path.clone(),
                branch: branch.clone(),
                from: base.clone(),
                reason: lock_reason.clone(),
            },
        );
        (Some(worktree_path), Some(lock_reason))
    } else {
        (None, None)
    };

    let report = Report {
        schema: SCHEMA,
        command: CommandName::Preview,
        branch: branch.clone(),
        base,
        base_oid,
        merges,
        tip: so_far,
        worktree: worktree.clone(),
        reason,
    };
    match args_in.format.effective_format() {
        Format::Text => {
            if let Some(wt) = &worktree {
                system.print(&format!("{}\n", wt.display()))?;
            } else {
                system.print(&format!("{branch} {so_far}\n"))?;
            }
        }
        Format::Json => print_json(system, &report)?,
    }
    Ok(Status::Done)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_preview_branch_name() {
        assert_eq!(preview_branch_name("open").unwrap(), "preview/open");
        assert_eq!(preview_branch_name("preview/open").unwrap(), "preview/open");
        assert_eq!(preview_branch_name("team/q1").unwrap(), "preview/team/q1");
        assert!(preview_branch_name("").is_err());
        assert!(preview_branch_name("preview/").is_err());
        assert!(preview_branch_name("../escape").is_err());
        assert!(preview_branch_name("has space").is_err());
    }

    #[test]
    fn test_parse_merge_tree_ok_and_conflicts() {
        let tree = "a".repeat(40);
        assert_eq!(
            parse_merge_tree_ok(&format!("{tree}\n")).unwrap(),
            Oid::from_hex(&tree).unwrap()
        );
        assert!(parse_merge_tree_ok("not-an-oid\n").is_err());

        let conflict_out = format!(
            "{tree}\nsrc/lib.rs\nREADME.md\nsrc/lib.rs\n\nAuto-merging src/lib.rs\nCONFLICT (content): Merge conflict in src/lib.rs\n"
        );
        assert_eq!(
            parse_merge_tree_conflicts(&conflict_out),
            vec!["src/lib.rs".to_owned(), "README.md".to_owned()]
        );
        assert_eq!(
            format_conflict("origin/main + a", "b", &["src/lib.rs".to_owned()]),
            "merge conflict between origin/main + a and b: src/lib.rs"
        );
    }
}
