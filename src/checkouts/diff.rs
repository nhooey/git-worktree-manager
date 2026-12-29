//! Pure stable-identity semantic diff between desired catalog entries and
//! observed local checkouts.
//!
//! Zero I/O: operates strictly over immutable `Catalog` and `ObservedCheckouts`
//! snapshots and returns typed `CheckoutDelta` and `Conflict` values.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::catalog::{Catalog, CatalogEntry, CheckoutPolicy, RepoId};
use super::observe::{ObservedCheckout, ObservedCheckouts};

/// How an observed checkout was matched to a desired catalog entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MatchSource {
    /// Exact `${canonical_root}/${forge}/${owner}/${repo}` path match.
    ExactPath,
    /// Matched via an entry in `moved_from`.
    MovedFrom,
    /// Matched via `origin` remote URL (or case-only canonical path match).
    OriginUrl,
}

/// Classification of one catalog entry or unmanaged local checkout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DeltaKind {
    /// Matches desired path, origin URL, and policy (or optional/absent and not on disk).
    InSync,
    /// Policy is `present` (and not archived), but no local checkout exists.
    Missing,
    /// Local checkout exists at a non-canonical path and should be safely moved.
    Misplaced,
    /// Local checkout sits at its canonical path, but `origin` URL differs from `clone_url`.
    RemoteDrift,
    /// Local checkout exists on disk while marked `archived` or `checkout_policy = absent`.
    ArchivedPresent,
    /// Local checkout exists on disk, but no catalog entry claims it.
    Unmanaged,
}

/// One classified repository delta produced by [`diff`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckoutDelta {
    pub kind: DeltaKind,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<RepoId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub canonical_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_path: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub match_source: Option<MatchSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub desired_clone_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub observed_origin_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_branch: Option<String>,
    #[serde(default)]
    pub fork: bool,
    pub needs_remote_update: bool,
    pub case_only_rename: bool,
}

impl CheckoutDelta {
    /// Whether this delta requires action during `plan` / `apply`.
    pub fn is_actionable(&self) -> bool {
        matches!(
            self.kind,
            DeltaKind::Missing
                | DeltaKind::Misplaced
                | DeltaKind::RemoteDrift
                | DeltaKind::ArchivedPresent
        )
    }
}

/// Ambiguity or duplicate identity conflict that stops reconciliation for the
/// affected repository rather than guessing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Conflict {
    /// Multiple local checkouts claim the same `(forge, owner, repo)` identity.
    DuplicateCheckouts { id: RepoId, paths: Vec<PathBuf> },
    /// One local checkout matches multiple desired catalog entries.
    AmbiguousMatch {
        path: PathBuf,
        candidates: Vec<RepoId>,
    },
    /// Required `forge = "local"` checkout is absent on disk and has no remote to clone.
    MissingLocalCheckout { id: RepoId, canonical_path: PathBuf },
}

/// Complete pure output of [`diff`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffResult {
    pub deltas: Vec<CheckoutDelta>,
    pub conflicts: Vec<Conflict>,
}

impl DiffResult {
    /// Whether every repository is in sync with zero conflicts and zero
    /// actionable deltas.
    pub fn is_clean(&self) -> bool {
        self.conflicts.is_empty() && !self.deltas.iter().any(CheckoutDelta::is_actionable)
    }
}

/// Computes the pure semantic diff between `desired` and `observed`.
///
/// Matching precedence:
/// 1. Exact `(forge, owner, repo)` path match under `observed.canonical_root`.
/// 2. `moved_from` identity match (prior canonical path or prior `origin` URL).
/// 3. `origin` remote URL match (or case-only canonical path mismatch).
pub fn diff(desired: &Catalog, observed: &ObservedCheckouts) -> DiffResult {
    let canonical = desired.canonicalize();
    let entries = &canonical.repositories;
    let checkouts = &observed.checkouts;

    // For each (entry_idx, checkout_idx), record the highest-precedence match.
    let mut entry_matches: BTreeMap<usize, Vec<(usize, MatchSource)>> = BTreeMap::new();
    let mut checkout_matches: BTreeMap<usize, Vec<(usize, MatchSource)>> = BTreeMap::new();

    for (entry_idx, entry) in entries.iter().enumerate() {
        for (checkout_idx, checkout) in checkouts.iter().enumerate() {
            if let Some(source) = match_checkout(entry, checkout, &observed.canonical_root) {
                entry_matches
                    .entry(entry_idx)
                    .or_default()
                    .push((checkout_idx, source));
                checkout_matches
                    .entry(checkout_idx)
                    .or_default()
                    .push((entry_idx, source));
            }
        }
    }

    let mut conflicts = Vec::new();
    let mut blocked_entries = BTreeSet::new();
    let mut blocked_checkouts = BTreeSet::new();

    // Detect one observed checkout claiming multiple desired entries.
    for (checkout_idx, matches) in &checkout_matches {
        if matches.len() > 1 {
            // If one match is ExactPath and another is not, still flag ambiguity
            // because a checkout at X's path with Y's origin is a real conflict.
            let candidates: Vec<RepoId> = matches
                .iter()
                .map(|(entry_idx, _)| entries[*entry_idx].id.clone())
                .collect();
            conflicts.push(Conflict::AmbiguousMatch {
                path: checkouts[*checkout_idx].path.clone(),
                candidates,
            });
            blocked_checkouts.insert(*checkout_idx);
            for (entry_idx, _) in matches {
                blocked_entries.insert(*entry_idx);
            }
        }
    }

    // Detect multiple observed checkouts claiming the same desired entry.
    for (entry_idx, matches) in &entry_matches {
        if matches.len() > 1 {
            let mut paths: Vec<PathBuf> = matches
                .iter()
                .map(|(checkout_idx, _)| checkouts[*checkout_idx].path.clone())
                .collect();
            paths.sort();
            conflicts.push(Conflict::DuplicateCheckouts {
                id: entries[*entry_idx].id.clone(),
                paths,
            });
            blocked_entries.insert(*entry_idx);
            for (checkout_idx, _) in matches {
                blocked_checkouts.insert(*checkout_idx);
            }
        }
    }

    let mut deltas = Vec::new();
    let mut claimed_checkouts = BTreeSet::new();

    for (entry_idx, entry) in entries.iter().enumerate() {
        if blocked_entries.contains(&entry_idx) {
            continue;
        }
        let canonical_path = entry.id.canonical_path(&observed.canonical_root);
        let matched = entry_matches
            .get(&entry_idx)
            .and_then(|list| list.first())
            .copied();

        match matched {
            Some((checkout_idx, source)) => {
                claimed_checkouts.insert(checkout_idx);
                let checkout = &checkouts[checkout_idx];
                let should_retire =
                    entry.archived || entry.checkout_policy == CheckoutPolicy::Absent;
                let needs_remote_update = !entry.id.is_local()
                    && checkout.origin_url.as_deref() != Some(entry.clone_url.as_str());
                let case_only_rename = checkout.path != canonical_path
                    && is_case_only_difference(&checkout.path, &canonical_path);

                let kind = if should_retire {
                    DeltaKind::ArchivedPresent
                } else if checkout.path != canonical_path {
                    DeltaKind::Misplaced
                } else if needs_remote_update {
                    DeltaKind::RemoteDrift
                } else {
                    DeltaKind::InSync
                };

                deltas.push(CheckoutDelta {
                    kind,
                    id: Some(entry.id.clone()),
                    canonical_path: Some(canonical_path),
                    observed_path: Some(checkout.path.clone()),
                    match_source: Some(source),
                    desired_clone_url: (!entry.id.is_local()).then(|| entry.clone_url.clone()),
                    observed_origin_url: checkout.origin_url.clone(),
                    default_branch: Some(entry.default_branch.clone()),
                    fork: entry.fork,
                    needs_remote_update,
                    case_only_rename,
                });
            }
            None => {
                if !entry.archived
                    && entry.checkout_policy == CheckoutPolicy::Present
                    && entry.id.is_local()
                {
                    conflicts.push(Conflict::MissingLocalCheckout {
                        id: entry.id.clone(),
                        canonical_path,
                    });
                    continue;
                }
                let kind = if !entry.archived && entry.checkout_policy == CheckoutPolicy::Present {
                    DeltaKind::Missing
                } else {
                    DeltaKind::InSync
                };
                deltas.push(CheckoutDelta {
                    kind,
                    id: Some(entry.id.clone()),
                    canonical_path: Some(canonical_path),
                    observed_path: None,
                    match_source: None,
                    desired_clone_url: (!entry.id.is_local()).then(|| entry.clone_url.clone()),
                    observed_origin_url: None,
                    default_branch: Some(entry.default_branch.clone()),
                    fork: entry.fork,
                    needs_remote_update: false,
                    case_only_rename: false,
                });
            }
        }
    }

    for (checkout_idx, checkout) in checkouts.iter().enumerate() {
        if claimed_checkouts.contains(&checkout_idx) || blocked_checkouts.contains(&checkout_idx) {
            continue;
        }
        deltas.push(CheckoutDelta {
            kind: DeltaKind::Unmanaged,
            id: None,
            canonical_path: None,
            observed_path: Some(checkout.path.clone()),
            match_source: None,
            desired_clone_url: None,
            observed_origin_url: checkout.origin_url.clone(),
            default_branch: None,
            fork: false,
            needs_remote_update: false,
            case_only_rename: false,
        });
    }

    DiffResult { deltas, conflicts }
}

/// Evaluates whether `checkout` matches `entry` in strict precedence order:
/// 1. Exact canonical path
/// 2. `moved_from` identity (canonical path or `origin` remote URL)
/// 3. `origin` remote URL (or case-only canonical path)
fn match_checkout(
    entry: &CatalogEntry,
    checkout: &ObservedCheckout,
    canonical_root: &Path,
) -> Option<MatchSource> {
    let canonical_path = entry.id.canonical_path(canonical_root);
    if checkout.path == canonical_path {
        return Some(MatchSource::ExactPath);
    }

    for prior in &entry.moved_from {
        if checkout.path == prior.canonical_path(canonical_root) {
            return Some(MatchSource::MovedFrom);
        }
        if let Some(parsed) = &checkout.parsed_origin
            && parsed.repo_id().eq_ignore_ascii_case(prior)
        {
            return Some(MatchSource::MovedFrom);
        }
    }

    if let Some(parsed) = &checkout.parsed_origin
        && parsed.repo_id().eq_ignore_ascii_case(&entry.id)
    {
        return Some(MatchSource::OriginUrl);
    }

    if is_case_only_difference(&checkout.path, &canonical_path) {
        return Some(MatchSource::OriginUrl);
    }

    None
}

/// True when `a` and `b` differ only in ASCII letter casing.
pub fn is_case_only_difference(a: &Path, b: &Path) -> bool {
    a != b
        && a.to_string_lossy()
            .eq_ignore_ascii_case(&b.to_string_lossy())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkouts::catalog::parse_remote_url;

    fn entry(repo: &str) -> CatalogEntry {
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

    fn observed_repo(path: &str, origin: Option<&str>) -> ObservedCheckout {
        ObservedCheckout {
            path: PathBuf::from(path),
            git_dir: PathBuf::from(path).join(".git"),
            origin_url: origin.map(str::to_owned),
            parsed_origin: origin.and_then(parse_remote_url),
            head_commit: Some("abc123".to_owned()),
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

    fn snapshot(checkouts: Vec<ObservedCheckout>) -> ObservedCheckouts {
        ObservedCheckouts {
            canonical_root: PathBuf::from("/git"),
            workspaces_root: Some(PathBuf::from("/ws")),
            legacy_roots: vec![PathBuf::from("/legacy")],
            canonical_root_volume: Some(1),
            checkouts,
        }
    }

    #[test]
    fn test_exact_match_in_sync_and_remote_drift() {
        let catalog = Catalog {
            schema_version: 1,
            repositories: vec![entry("alpha"), entry("beta"), entry("gamma")],
        };
        let obs = snapshot(vec![
            observed_repo(
                "/git/github.com/nhooey/alpha",
                Some("git@github.com:nhooey/alpha.git"),
            ),
            observed_repo(
                "/git/github.com/nhooey/beta",
                Some("https://github.com/nhooey/beta.git"),
            ),
            observed_repo("/legacy/stray", Some("git@github.com:someone/stray.git")),
        ]);
        let res = diff(&catalog, &obs);
        assert!(res.conflicts.is_empty());
        assert_eq!(res.deltas.len(), 4);
        assert_eq!(res.deltas[0].kind, DeltaKind::InSync);
        assert_eq!(res.deltas[1].kind, DeltaKind::RemoteDrift);
        assert!(res.deltas[1].needs_remote_update);
        assert_eq!(res.deltas[2].kind, DeltaKind::Missing);
        assert_eq!(res.deltas[3].kind, DeltaKind::Unmanaged);
    }

    #[test]
    fn test_moved_from_match_classifies_misplaced_with_remote_update() {
        let mut renamed = entry("new-name");
        renamed.moved_from = vec![RepoId::new("github.com", "nhooey", "old-name")];
        let catalog = Catalog {
            schema_version: 1,
            repositories: vec![renamed],
        };
        let obs = snapshot(vec![observed_repo(
            "/git/github.com/nhooey/old-name",
            Some("git@github.com:nhooey/old-name.git"),
        )]);
        let res = diff(&catalog, &obs);
        assert!(res.conflicts.is_empty());
        assert_eq!(res.deltas.len(), 1);
        assert_eq!(res.deltas[0].kind, DeltaKind::Misplaced);
        assert_eq!(res.deltas[0].match_source, Some(MatchSource::MovedFrom));
        assert!(res.deltas[0].needs_remote_update);
    }

    #[test]
    fn test_duplicate_checkouts_produce_conflict_without_stopping_other_repos() {
        let catalog = Catalog {
            schema_version: 1,
            repositories: vec![entry("dup"), entry("ok")],
        };
        let obs = snapshot(vec![
            observed_repo(
                "/git/github.com/nhooey/dup",
                Some("git@github.com:nhooey/dup.git"),
            ),
            observed_repo("/legacy/dup", Some("git@github.com:nhooey/dup.git")),
            observed_repo(
                "/git/github.com/nhooey/ok",
                Some("git@github.com:nhooey/ok.git"),
            ),
        ]);
        let res = diff(&catalog, &obs);
        assert_eq!(res.conflicts.len(), 1);
        assert!(matches!(
            &res.conflicts[0],
            Conflict::DuplicateCheckouts { id, paths }
                if id.repo == "dup" && paths.len() == 2
        ));
        assert_eq!(res.deltas.len(), 1);
        assert_eq!(res.deltas[0].kind, DeltaKind::InSync);
        assert_eq!(
            res.deltas[0].id.as_ref().map(|id| id.repo.as_str()),
            Some("ok")
        );
    }

    #[test]
    fn test_archived_present_and_optional_absent() {
        let mut arch = entry("retired");
        arch.archived = true;
        arch.checkout_policy = CheckoutPolicy::Optional;
        let mut opt = entry("forked");
        opt.fork = true;
        opt.checkout_policy = CheckoutPolicy::Optional;
        let catalog = Catalog {
            schema_version: 1,
            repositories: vec![arch, opt],
        };
        let obs = snapshot(vec![observed_repo(
            "/git/github.com/nhooey/retired",
            Some("git@github.com:nhooey/retired.git"),
        )]);
        let res = diff(&catalog, &obs);
        assert!(res.conflicts.is_empty());
        assert_eq!(res.deltas.len(), 2);
        // Sorted by id: forked then retired
        assert_eq!(res.deltas[0].kind, DeltaKind::InSync);
        assert_eq!(res.deltas[0].observed_path, None);
        assert_eq!(res.deltas[1].kind, DeltaKind::ArchivedPresent);
    }
}
