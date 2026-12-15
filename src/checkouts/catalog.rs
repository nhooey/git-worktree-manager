//! Multi-forge repository catalog models, canonical normal-form serialization,
//! and remote URL parsing.
//!
//! Matches `schemas/multi-forge-catalog.v1.schema.json`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::system::Failure;

/// The supported multi-forge catalog schema version.
pub const CATALOG_SCHEMA_VERSION: u32 = 1;

/// Stable repository identity tuple `(forge, owner, repo)`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepoId {
    pub forge: String,
    pub owner: String,
    pub repo: String,
}

impl RepoId {
    pub fn new(
        forge: impl Into<String>,
        owner: impl Into<String>,
        repo: impl Into<String>,
    ) -> Self {
        Self {
            forge: forge.into(),
            owner: owner.into(),
            repo: repo.into(),
        }
    }

    /// Canonical local checkout path: `${root}/${forge}/${owner}/${repo}`.
    pub fn canonical_path(&self, root: &Path) -> PathBuf {
        root.join(&self.forge).join(&self.owner).join(&self.repo)
    }

    /// Canonical linked workspaces container path: `${workspaces_root}/${forge}/${owner}/${repo}`.
    pub fn workspaces_path(&self, workspaces_root: &Path) -> PathBuf {
        workspaces_root
            .join(&self.forge)
            .join(&self.owner)
            .join(&self.repo)
    }

    /// Case-insensitive identity comparison used for remote URL matching.
    pub fn eq_ignore_ascii_case(&self, other: &Self) -> bool {
        self.forge.eq_ignore_ascii_case(&other.forge)
            && self.owner.eq_ignore_ascii_case(&other.owner)
            && self.repo.eq_ignore_ascii_case(&other.repo)
    }
}

impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}/{}", self.forge, self.owner, self.repo)
    }
}

/// Desired local checkout presence policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CheckoutPolicy {
    Present,
    Optional,
    Absent,
}

impl fmt::Display for CheckoutPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Present => f.write_str("present"),
            Self::Optional => f.write_str("optional"),
            Self::Absent => f.write_str("absent"),
        }
    }
}

/// One repository entry in the canonical multi-forge catalog.
///
/// Field order is alphabetical so `serde_json` emits canonical key order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CatalogEntry {
    pub archived: bool,
    pub checkout_policy: CheckoutPolicy,
    pub clone_url: String,
    pub default_branch: String,
    pub fork: bool,
    pub id: RepoId,
    pub moved_from: Vec<RepoId>,
    pub provenance: Vec<String>,
    pub topics: Vec<String>,
    pub upstream: Option<RepoId>,
}

/// Top-level multi-forge catalog document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub schema_version: u32,
    pub repositories: Vec<CatalogEntry>,
}

impl Catalog {
    /// Parses and validates a catalog from JSON bytes.
    pub fn parse(bytes: &[u8]) -> Result<Self, Failure> {
        let catalog: Self = serde_json::from_slice(bytes)
            .map_err(|error| Failure::unreadable(format!("invalid catalog JSON: {error}")))?;
        catalog.validate()?;
        Ok(catalog)
    }

    /// Validates schema invariants required by `multi-forge-catalog.v1.schema.json`.
    pub fn validate(&self) -> Result<(), Failure> {
        if self.schema_version != CATALOG_SCHEMA_VERSION {
            return Err(Failure::unreadable(format!(
                "unsupported catalog schema_version {}; expected {CATALOG_SCHEMA_VERSION}",
                self.schema_version
            )));
        }
        let mut seen = BTreeSet::new();
        for entry in &self.repositories {
            validate_repo_id(&entry.id, "id")?;
            if !seen.insert(&entry.id) {
                return Err(Failure::unreadable(format!(
                    "duplicate catalog entry for {}",
                    entry.id
                )));
            }
            if entry.clone_url.trim().is_empty() {
                return Err(Failure::unreadable(format!(
                    "catalog entry {} has empty clone_url",
                    entry.id
                )));
            }
            if entry.default_branch.trim().is_empty() {
                return Err(Failure::unreadable(format!(
                    "catalog entry {} has empty default_branch",
                    entry.id
                )));
            }
            if entry.provenance.is_empty()
                || entry.provenance.iter().any(|item| item.trim().is_empty())
            {
                return Err(Failure::unreadable(format!(
                    "catalog entry {} must have non-empty provenance",
                    entry.id
                )));
            }
            if entry.topics.iter().any(|topic| topic.trim().is_empty()) {
                return Err(Failure::unreadable(format!(
                    "catalog entry {} contains an empty topic",
                    entry.id
                )));
            }
            for prior in &entry.moved_from {
                validate_repo_id(prior, "moved_from")?;
            }
            if let Some(upstream) = &entry.upstream {
                validate_repo_id(upstream, "upstream")?;
            }
        }
        Ok(())
    }

    /// Returns a normalized copy with sorted repositories, sorted deduplicated
    /// lowercase topics, and order-preserving deduplicated `moved_from` and
    /// `provenance`.
    pub fn canonicalize(&self) -> Self {
        let mut repositories: Vec<CatalogEntry> = self
            .repositories
            .iter()
            .map(|entry| CatalogEntry {
                archived: entry.archived,
                checkout_policy: entry.checkout_policy,
                clone_url: entry.clone_url.clone(),
                default_branch: entry.default_branch.clone(),
                fork: entry.fork,
                id: RepoId {
                    forge: entry.id.forge.to_ascii_lowercase(),
                    owner: entry.id.owner.clone(),
                    repo: entry.id.repo.clone(),
                },
                moved_from: dedup_preserving_order(
                    entry
                        .moved_from
                        .iter()
                        .map(|prior| RepoId {
                            forge: prior.forge.to_ascii_lowercase(),
                            owner: prior.owner.clone(),
                            repo: prior.repo.clone(),
                        })
                        .collect(),
                ),
                provenance: dedup_preserving_order(entry.provenance.clone()),
                topics: entry
                    .topics
                    .iter()
                    .map(|topic| topic.to_ascii_lowercase())
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                upstream: entry.upstream.as_ref().map(|up| RepoId {
                    forge: up.forge.to_ascii_lowercase(),
                    owner: up.owner.clone(),
                    repo: up.repo.clone(),
                }),
            })
            .collect();
        repositories.sort_by(|a, b| a.id.cmp(&b.id));
        Self {
            schema_version: self.schema_version,
            repositories,
        }
    }

    /// Serializes the canonicalized catalog to deterministic compact JSON.
    pub fn to_canonical_json(&self) -> Result<String, Failure> {
        serde_json::to_string(&self.canonicalize())
            .map_err(|error| Failure::step_failed(format!("catalog JSON: {error}")))
    }
}

fn validate_repo_id(id: &RepoId, field: &str) -> Result<(), Failure> {
    let forge = id.forge.trim();
    let owner = id.owner.trim();
    let repo = id.repo.trim();
    if forge.is_empty() || owner.is_empty() || repo.is_empty() {
        return Err(Failure::unreadable(format!(
            "catalog {field} must have non-empty forge, owner, and repo"
        )));
    }
    if forge.contains('/') || matches!(forge, "." | "..") {
        return Err(Failure::unreadable(format!(
            "catalog {field} forge '{forge}' must be a single path segment"
        )));
    }
    if repo.contains('/') || matches!(repo, "." | "..") {
        return Err(Failure::unreadable(format!(
            "catalog {field} repo '{repo}' must be a single path segment"
        )));
    }
    if owner
        .split('/')
        .any(|seg| seg.is_empty() || matches!(seg, "." | ".."))
    {
        return Err(Failure::unreadable(format!(
            "catalog {field} owner '{owner}' contains an invalid path segment"
        )));
    }
    Ok(())
}

fn dedup_preserving_order<T: Eq + Clone>(items: Vec<T>) -> Vec<T> {
    items.into_iter().fold(Vec::new(), |mut acc, item| {
        if !acc.contains(&item) {
            acc.push(item);
        }
        acc
    })
}

/// Transport protocol of a parsed git remote URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RemoteProtocol {
    Ssh,
    Https,
    Http,
    File,
    Other,
}

/// Parsed components of a git `origin` remote URL.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedRemote {
    pub forge: String,
    pub host: String,
    pub owner: String,
    pub repo: String,
    pub protocol: RemoteProtocol,
    pub raw: String,
}

impl ParsedRemote {
    pub fn repo_id(&self) -> RepoId {
        RepoId::new(self.forge.clone(), self.owner.clone(), self.repo.clone())
    }
}

/// Built-in SSH host alias to canonical FQDN forge mappings (empty by default;
/// pass host aliases via `--ssh-alias` or caller configuration).
pub const DEFAULT_SSH_HOST_ALIASES: &[(&str, &str)] = &[];

/// Maps a remote hostname (or SSH host alias) to its canonical FQDN forge
/// identifier (e.g. `github.com`, `gitlab.com`, `codeberg.org`,
/// `git.example.com`), resolving configured `aliases`.
pub fn canonicalize_host(host: &str, aliases: &BTreeMap<String, String>) -> String {
    let lower = host.to_ascii_lowercase();
    if let Some(mapped) = aliases.get(&lower) {
        return mapped.to_ascii_lowercase();
    }
    for (alias, canonical) in DEFAULT_SSH_HOST_ALIASES {
        if lower == *alias {
            return (*canonical).to_owned();
        }
    }
    lower
}

/// Maps a remote hostname to its canonical FQDN forge identifier using built-in
/// SSH host alias defaults (no collapsing of `github.com` -> `github`).
pub fn host_to_forge(host: &str) -> String {
    canonicalize_host(host, &BTreeMap::new())
}

/// Parses an SSH, HTTPS, HTTP, or file git remote URL into
/// `(forge, namespace, repo, protocol)`, preserving multi-segment namespaces
/// (such as GitLab/GHE subgroups) and resolving built-in SSH host aliases.
pub fn parse_remote_url(raw: &str) -> Option<ParsedRemote> {
    parse_remote_url_with_aliases(raw, &BTreeMap::new())
}

/// Parses a git remote URL with additional `ssh_aliases` (`alias -> canonical_fqdn`).
pub fn parse_remote_url_with_aliases(
    raw: &str,
    ssh_aliases: &BTreeMap<String, String>,
) -> Option<ParsedRemote> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let url = gix::url::parse(gix::bstr::BStr::new(trimmed)).ok()?;
    let protocol = match url.scheme {
        gix::url::Scheme::Ssh => RemoteProtocol::Ssh,
        gix::url::Scheme::Https => RemoteProtocol::Https,
        gix::url::Scheme::Http => RemoteProtocol::Http,
        gix::url::Scheme::File => RemoteProtocol::File,
        _ => RemoteProtocol::Other,
    };
    let host = url.host().map(str::to_ascii_lowercase).unwrap_or_default();
    let path = url.path.to_string();
    let segments: Vec<&str> = path
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    if segments.len() < 2 {
        return None;
    }
    let repo_raw = *segments.last()?;
    let namespace_parts = if protocol == RemoteProtocol::File && host.is_empty() {
        &segments[segments.len() - 2..segments.len() - 1]
    } else {
        &segments[..segments.len() - 1]
    };
    let repo = repo_raw.strip_suffix(".git").unwrap_or(repo_raw);
    if repo.is_empty()
        || matches!(repo, "." | "..")
        || namespace_parts
            .iter()
            .any(|seg| seg.is_empty() || matches!(*seg, "." | ".."))
    {
        return None;
    }
    let owner = namespace_parts.join("/");
    let forge = if host.is_empty() {
        "local".to_owned()
    } else {
        canonicalize_host(&host, ssh_aliases)
    };
    Some(ParsedRemote {
        forge,
        host,
        owner,
        repo: repo.to_owned(),
        protocol,
        raw: trimmed.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_remote_url_ssh_https_fqdn_aliases_and_subgroups() {
        let ssh = parse_remote_url("git@github.com:nhooey/git-worktree-manager.git").expect("ssh");
        assert_eq!(ssh.forge, "github.com");
        assert_eq!(ssh.owner, "nhooey");
        assert_eq!(ssh.repo, "git-worktree-manager");
        assert_eq!(ssh.protocol, RemoteProtocol::Ssh);

        let https =
            parse_remote_url("https://github.com/nhooey/git-worktree-manager.git").expect("https");
        assert_eq!(https.forge, "github.com");
        assert_eq!(https.owner, "nhooey");
        assert_eq!(https.repo, "git-worktree-manager");
        assert_eq!(https.protocol, RemoteProtocol::Https);

        let codeberg =
            parse_remote_url("ssh://git@codeberg.org/nhooey/example.git").expect("codeberg");
        assert_eq!(codeberg.forge, "codeberg.org");
        assert_eq!(codeberg.owner, "nhooey");
        assert_eq!(codeberg.repo, "example");
        assert_eq!(codeberg.protocol, RemoteProtocol::Ssh);

        // Custom SSH host alias mapping resolves to canonical FQDN.
        let mut custom = BTreeMap::new();
        custom.insert("gh-work".to_owned(), "github.com".to_owned());
        let custom_parsed =
            parse_remote_url_with_aliases("git@gh-work:acme/service.git", &custom).expect("custom");
        assert_eq!(custom_parsed.forge, "github.com");
        assert_eq!(custom_parsed.owner, "acme");
        assert_eq!(custom_parsed.repo, "service");

        // Multi-segment GitLab / GHE subgroups are preserved intact.
        let gitlab = parse_remote_url("git@git.example.com:acme/infra/service.git")
            .expect("gitlab subgroup");
        assert_eq!(gitlab.forge, "git.example.com");
        assert_eq!(gitlab.owner, "acme/infra");
        assert_eq!(gitlab.repo, "service");

        let nested =
            parse_remote_url("https://gitlab.com/example-org/subteam/engine.git").expect("nested");
        assert_eq!(nested.forge, "gitlab.com");
        assert_eq!(nested.owner, "example-org/subteam");
        assert_eq!(nested.repo, "engine");
        assert_eq!(
            nested.repo_id().canonical_path(Path::new("/code/repos")),
            PathBuf::from("/code/repos/gitlab.com/example-org/subteam/engine")
        );
    }

    #[test]
    fn test_catalog_canonical_json_is_order_independent() {
        let first = Catalog {
            schema_version: 1,
            repositories: vec![
                CatalogEntry {
                    archived: false,
                    checkout_policy: CheckoutPolicy::Present,
                    clone_url: "git@github.com:nhooey/b.git".to_owned(),
                    default_branch: "main".to_owned(),
                    fork: false,
                    id: RepoId::new("GitHub", "nhooey", "b"),
                    moved_from: vec![],
                    provenance: vec!["github/repos.nix".to_owned()],
                    topics: vec!["Rust".to_owned(), "cli".to_owned(), "rust".to_owned()],
                    upstream: None,
                },
                CatalogEntry {
                    archived: false,
                    checkout_policy: CheckoutPolicy::Present,
                    clone_url: "git@github.com:nhooey/a.git".to_owned(),
                    default_branch: "main".to_owned(),
                    fork: false,
                    id: RepoId::new("github", "nhooey", "a"),
                    moved_from: vec![],
                    provenance: vec!["github/repos.nix".to_owned()],
                    topics: vec!["nix".to_owned()],
                    upstream: None,
                },
            ],
        };
        let second = Catalog {
            schema_version: 1,
            repositories: vec![first.repositories[1].clone(), first.repositories[0].clone()],
        };
        assert_eq!(
            first.to_canonical_json().expect("first"),
            second.to_canonical_json().expect("second")
        );
    }
}
