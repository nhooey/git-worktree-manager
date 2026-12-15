//! Canonical checkout reconciliation across `${repos_root}/${forge}/${namespace}/${repo}`
//! with optional external linked worktrees under `${workspaces_root}/${forge}/${namespace}/${repo}/${workspace}`
//! (falling back neutrally to sibling `<repo>.worktrees/` when unconfigured)
//! and optional atomic views symlink swapping.
//!
//! - [`catalog`]: multi-forge catalog models, validation, canonical JSON, and remote URL parsing.
//! - [`observe`]: read-only filesystem and git observer returning immutable snapshots.
//! - [`diff`]: pure stable-identity semantic diff (`exact path` -> `moved_from` -> `origin` URL).
//! - [`plan`]: pure DAG planner emitting typed operations with preconditions and postconditions.
//! - [`preflight`]: move-graph, filesystem, git-lock, and views-symlink safety validator.
//! - [`script`]: single auditable migration script emitter supporting `--dry-run`.
//! - [`trust`]: harness-agnostic workspace trust adapter interface and extensible registry.
//! - [`apply`]: idempotent DAG executor with postcondition checks and bare-repo archiving.

pub mod apply;
pub mod catalog;
pub mod diff;
pub mod observe;
pub mod plan;
pub mod preflight;
pub mod script;
pub mod trust;

#[cfg(test)]
mod tests;
