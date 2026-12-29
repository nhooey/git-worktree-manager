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

    /// Whether this repository belongs to the remote-less `local` forge.
    pub fn is_local(&self) -> bool {
        self.forge.eq_ignore_ascii_case("local")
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

/// Repository visibility level in the multi-forge catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Visibility {
    Public,
    Private,
    Internal,
}

impl fmt::Display for Visibility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Public => f.write_str("public"),
            Self::Private => f.write_str("private"),
            Self::Internal => f.write_str("internal"),
        }
    }
}

/// Repository role classification in the multi-forge catalog.
///
/// Known canonical roles decode to typed variants; any other valid lowercase
/// hyphenated taxonomy slug decodes to [`Self::Other`] so additive catalog
/// taxonomy updates remain forward-compatible.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum TaxonomyRole {
    Cli,
    Config,
    Docs,
    Experiment,
    Extension,
    Library,
    Packaging,
    Plugin,
    SkillPack,
    Other(String),
}

impl TaxonomyRole {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Cli => "cli",
            Self::Config => "config",
            Self::Docs => "docs",
            Self::Experiment => "experiment",
            Self::Extension => "extension",
            Self::Library => "library",
            Self::Packaging => "packaging",
            Self::Plugin => "plugin",
            Self::SkillPack => "skill-pack",
            Self::Other(slug) => slug.as_str(),
        }
    }
}

impl fmt::Display for TaxonomyRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for TaxonomyRole {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for TaxonomyRole {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        match raw.as_str() {
            "cli" => Ok(Self::Cli),
            "config" => Ok(Self::Config),
            "docs" => Ok(Self::Docs),
            "experiment" => Ok(Self::Experiment),
            "extension" => Ok(Self::Extension),
            "library" => Ok(Self::Library),
            "packaging" => Ok(Self::Packaging),
            "plugin" => Ok(Self::Plugin),
            "skill-pack" => Ok(Self::SkillPack),
            _ if is_taxonomy_slug(&raw) => Ok(Self::Other(raw)),
            _ => Err(serde::de::Error::custom(format!(
                "invalid role slug `{raw}`: expected lowercase hyphenated slug"
            ))),
        }
    }
}

/// Rejects explicit JSON `null` for `visibility` (absent fields default to `None`).
fn deserialize_optional_visibility<'de, D>(deserializer: D) -> Result<Option<Visibility>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Visibility::deserialize(deserializer).map(Some)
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub domain: Vec<String>,
    pub fork: bool,
    pub id: RepoId,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initiative: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_visibility"
    )]
    pub intended_visibility: Option<Visibility>,
    pub moved_from: Vec<RepoId>,
    pub provenance: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<TaxonomyRole>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stack: Vec<String>,
    pub topics: Vec<String>,
    pub upstream: Option<RepoId>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_visibility"
    )]
    pub visibility: Option<Visibility>,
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
            validate_taxonomy_list(&entry.id, "domain", &entry.domain, is_taxonomy_domain)?;
            validate_taxonomy_list(&entry.id, "initiative", &entry.initiative, is_taxonomy_slug)?;
            validate_taxonomy_list(&entry.id, "stack", &entry.stack, is_taxonomy_slug)?;
            if entry.visibility == Some(Visibility::Public)
                && entry.intended_visibility == Some(Visibility::Private)
            {
                return Err(Failure::unreadable(format!(
                    "catalog entry {} cannot have visibility \"public\" with intended_visibility \"private\"",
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
                domain: sorted_unique(&entry.domain),
                fork: entry.fork,
                id: RepoId {
                    forge: entry.id.forge.to_ascii_lowercase(),
                    owner: entry.id.owner.clone(),
                    repo: entry.id.repo.clone(),
                },
                initiative: sorted_unique(&entry.initiative),
                intended_visibility: entry.intended_visibility,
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
                role: entry.role.clone(),
                stack: sorted_unique(&entry.stack),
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
                visibility: entry.visibility,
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

fn is_taxonomy_slug(value: &str) -> bool {
    !value.is_empty()
        && value.split('-').all(|seg| {
            !seg.is_empty()
                && seg
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
}

fn is_taxonomy_domain(value: &str) -> bool {
    !value.is_empty() && value.split('/').all(is_taxonomy_slug)
}

fn validate_taxonomy_list(
    id: &RepoId,
    field: &str,
    items: &[String],
    valid: fn(&str) -> bool,
) -> Result<(), Failure> {
    let mut seen = BTreeSet::new();
    for item in items {
        if !valid(item) {
            return Err(Failure::unreadable(format!(
                "catalog entry {id} has invalid {field} value '{item}'"
            )));
        }
        if !seen.insert(item.as_str()) {
            return Err(Failure::unreadable(format!(
                "catalog entry {id} has duplicate {field} value '{item}'"
            )));
        }
    }
    Ok(())
}

fn sorted_unique(items: &[String]) -> Vec<String> {
    items
        .iter()
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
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
                    domain: vec![],
                    fork: false,
                    id: RepoId::new("GitHub", "nhooey", "b"),
                    initiative: vec![],
                    intended_visibility: None,
                    moved_from: vec![],
                    provenance: vec!["github/repos.nix".to_owned()],
                    role: None,
                    stack: vec![],
                    topics: vec!["Rust".to_owned(), "cli".to_owned(), "rust".to_owned()],
                    upstream: None,
                    visibility: None,
                },
                CatalogEntry {
                    archived: false,
                    checkout_policy: CheckoutPolicy::Present,
                    clone_url: "git@github.com:nhooey/a.git".to_owned(),
                    default_branch: "main".to_owned(),
                    domain: vec![],
                    fork: false,
                    id: RepoId::new("github", "nhooey", "a"),
                    initiative: vec![],
                    intended_visibility: None,
                    moved_from: vec![],
                    provenance: vec!["github/repos.nix".to_owned()],
                    role: None,
                    stack: vec![],
                    topics: vec!["nix".to_owned()],
                    upstream: None,
                    visibility: None,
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

    #[test]
    fn test_catalog_parses_optional_taxonomy_and_visibility_fields() {
        let with_taxonomy = Catalog::parse(include_bytes!(
            "../../tests/fixtures/catalog/with-taxonomy.json"
        ))
        .expect("catalog with taxonomy fields");
        assert_eq!(with_taxonomy.repositories.len(), 3);

        let cli = &with_taxonomy.repositories[0];
        assert_eq!(cli.visibility, Some(Visibility::Public));
        assert_eq!(cli.role, Some(TaxonomyRole::Cli));
        assert_eq!(cli.stack, vec!["nix-flake", "rust"]);
        assert_eq!(cli.domain, vec!["devtools/git", "nix/builders"]);
        assert_eq!(cli.initiative, vec!["workspace-hygiene"]);

        let skills = &with_taxonomy.repositories[1];
        assert_eq!(skills.visibility, Some(Visibility::Private));
        assert_eq!(skills.role, Some(TaxonomyRole::SkillPack));
        assert_eq!(skills.stack, vec!["markdown"]);
        assert_eq!(skills.domain, vec!["agents"]);
        assert!(skills.initiative.is_empty());

        let internal = &with_taxonomy.repositories[2];
        assert_eq!(internal.visibility, Some(Visibility::Internal));
        assert_eq!(internal.role, None);
        assert!(internal.stack.is_empty());
        assert!(internal.domain.is_empty());
        assert!(internal.initiative.is_empty());

        // Round-trip through canonical JSON preserves taxonomy and visibility fields.
        let canonical = with_taxonomy.to_canonical_json().expect("canonical json");
        let reparsed = Catalog::parse(canonical.as_bytes()).expect("reparse canonical");
        assert_eq!(reparsed, with_taxonomy.canonicalize());
    }

    #[test]
    fn test_catalog_parses_without_optional_taxonomy_fields() {
        let without = Catalog::parse(include_bytes!(
            "../../tests/fixtures/catalog/without-taxonomy.json"
        ))
        .expect("catalog without optional taxonomy fields");
        assert_eq!(without.repositories.len(), 1);
        let entry = &without.repositories[0];
        assert_eq!(entry.visibility, None);
        assert_eq!(entry.role, None);
        assert!(entry.stack.is_empty());
        assert!(entry.domain.is_empty());
        assert!(entry.initiative.is_empty());
    }

    #[test]
    fn test_catalog_rejects_unknown_fields_and_invalid_taxonomy_values() {
        let unknown = Catalog::parse(include_bytes!(
            "../../tests/fixtures/catalog/unknown-field.json"
        ))
        .expect_err("unknown field must be rejected");
        assert!(
            unknown.detail.contains("unexpected_garbage"),
            "unexpected error: {}",
            unknown.detail
        );

        let null_vis = Catalog::parse(include_bytes!(
            "../../tests/fixtures/catalog/null-visibility.json"
        ))
        .expect_err("null visibility must be rejected");
        assert!(
            null_vis.detail.contains("invalid catalog JSON"),
            "unexpected error: {}",
            null_vis.detail
        );

        let bad_slug = Catalog::parse(include_bytes!(
            "../../tests/fixtures/catalog/invalid-taxonomy-slug.json"
        ))
        .expect_err("invalid taxonomy slug must be rejected");
        assert!(
            bad_slug.detail.contains("invalid stack value"),
            "unexpected error: {}",
            bad_slug.detail
        );

        // Duplicate taxonomy entries violate schema uniqueItems.
        let mut dup = Catalog::parse(include_bytes!(
            "../../tests/fixtures/catalog/without-taxonomy.json"
        ))
        .expect("baseline");
        dup.repositories[0].domain = vec!["nix/builders".to_owned(), "nix/builders".to_owned()];
        let err = dup.validate().expect_err("duplicate domain must fail");
        assert!(err.detail.contains("duplicate domain"), "{}", err.detail);

        // Staged private -> public intended_visibility is valid, while public -> private is rejected.
        let mut staged = Catalog::parse(include_bytes!(
            "../../tests/fixtures/catalog/without-taxonomy.json"
        ))
        .expect("baseline");
        staged.repositories[0].visibility = Some(Visibility::Private);
        staged.repositories[0].intended_visibility = Some(Visibility::Public);
        staged
            .validate()
            .expect("staged private repo must be valid");
        let reparsed = Catalog::parse(
            staged
                .to_canonical_json()
                .expect("canonical json")
                .as_bytes(),
        )
        .expect("reparse staged");
        assert_eq!(
            reparsed.repositories[0].intended_visibility,
            Some(Visibility::Public)
        );

        staged.repositories[0].visibility = Some(Visibility::Public);
        staged.repositories[0].intended_visibility = Some(Visibility::Private);
        let conflict = staged
            .validate()
            .expect_err("public visibility with private intended_visibility must fail");
        assert!(
            conflict.detail.contains("intended_visibility"),
            "{}",
            conflict.detail
        );
    }

    #[test]
    fn test_taxonomy_role_supports_docs_packaging_and_forward_compatible_slugs() {
        let mut cat = Catalog::parse(include_bytes!(
            "../../tests/fixtures/catalog/without-taxonomy.json"
        ))
        .expect("baseline");

        for (raw, expected) in [
            ("docs", TaxonomyRole::Docs),
            ("packaging", TaxonomyRole::Packaging),
            ("spec-book", TaxonomyRole::Other("spec-book".to_owned())),
        ] {
            cat.repositories[0].role = Some(expected.clone());
            let json = cat.to_canonical_json().expect("serialize role");
            assert!(json.contains(&format!("\"role\":\"{raw}\"")), "{json}");
            let reparsed = Catalog::parse(json.as_bytes()).expect("reparse role");
            assert_eq!(reparsed.repositories[0].role, Some(expected));
        }

        let malformed = r#"{"schema_version":1,"repositories":[{"archived":false,"checkout_policy":"present","clone_url":"local:alice/demo","default_branch":"main","fork":false,"id":{"forge":"local","owner":"alice","repo":"demo"},"moved_from":[],"provenance":["local"],"role":"Bad Role","topics":[],"upstream":null}]}"#;
        let err = Catalog::parse(malformed.as_bytes()).expect_err("malformed role must fail");
        assert!(err.detail.contains("invalid role slug"), "{}", err.detail);
    }
}
