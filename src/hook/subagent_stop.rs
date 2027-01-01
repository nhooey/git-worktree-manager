//! Claude Code `SubagentStop` hook: pure payload validation and registered
//! agent-worktree resolution.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::commands::release::{self, ReleaseDecision};
use crate::hook::envelope::{SubagentStopPayload, parse_subagent_stop};
use crate::read::WorktreeLockInfo;

/// Relative path inside a checkout where Claude Code places a subagent's
/// worktree.
const CLAUDE_WORKTREES_REL: &str = ".claude/worktrees";

/// Validated `SubagentStop` event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    pub agent_id: String,
    pub cwd: Option<PathBuf>,
}

/// Whether `agent_id` uses only the characters Claude Code emits
/// (`[A-Za-z0-9_-]+`), rejecting path separators and traversal segments.
pub fn is_valid_agent_id(agent_id: &str) -> bool {
    !agent_id.is_empty()
        && agent_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-')
}

/// Parses and validates a `SubagentStop` stdin payload.
pub fn parse_event(input: &[u8]) -> Option<Event> {
    let SubagentStopPayload { agent_id, cwd } = parse_subagent_stop(input)?;
    is_valid_agent_id(&agent_id).then_some(Event { agent_id, cwd })
}

/// Candidate worktree paths for `agent_id` under `cwd_top` and `main`,
/// checked in order against git's registered linked worktree list.
pub fn candidate_paths(cwd_top: &Path, main: Option<&Path>, agent_id: &str) -> Vec<PathBuf> {
    let folder = format!("agent-{agent_id}");
    let rel = Path::new(CLAUDE_WORKTREES_REL).join(&folder);
    let mut candidates = Vec::new();
    let mut push_unique = |path: PathBuf| {
        if !candidates.contains(&path) {
            candidates.push(path);
        }
    };
    push_unique(cwd_top.join(&rel));
    if let Some(main_dir) = main {
        push_unique(main_dir.join(&rel));
    }
    if cwd_top.file_name() == Some(OsStr::new(&folder)) {
        push_unique(cwd_top.to_path_buf());
    }
    candidates
}

/// Finds the registered linked worktree belonging to `agent_id` by matching
/// resolved candidate paths against `registered` (whose `path` entries are
/// already resolved real paths).
pub fn resolve_agent_worktree<'a>(
    resolved_candidates: &[PathBuf],
    registered: &'a [WorktreeLockInfo],
) -> Option<&'a WorktreeLockInfo> {
    resolved_candidates
        .iter()
        .find_map(|candidate| registered.iter().find(|entry| entry.path == *candidate))
}

/// Pure lock-release decision for the matched agent worktree.
pub fn decide_unlock(worktree: &WorktreeLockInfo, agent_id: &str) -> ReleaseDecision {
    release::decide(worktree.lock.as_ref(), Some(agent_id))
}

#[cfg(test)]
mod tests {
    use jiff::tz::TimeZone;

    use super::*;
    use crate::lock;

    fn locked(path: &str, reason: &str) -> WorktreeLockInfo {
        WorktreeLockInfo {
            path: PathBuf::from(path),
            lock: Some(lock::parse(reason, &TimeZone::UTC)),
        }
    }

    fn unlocked(path: &str) -> WorktreeLockInfo {
        WorktreeLockInfo {
            path: PathBuf::from(path),
            lock: None,
        }
    }

    #[test]
    fn test_is_valid_agent_id() {
        assert!(is_valid_agent_id("abc123"));
        assert!(is_valid_agent_id("agent_1-foo"));
        assert!(!is_valid_agent_id(""));
        assert!(!is_valid_agent_id("../agent-abc123"));
        assert!(!is_valid_agent_id("a/b"));
        assert!(!is_valid_agent_id("a b"));
    }

    #[test]
    fn test_parse_event_rejects_traversal_and_invalid_json() {
        assert_eq!(
            parse_event(br#"{"cwd":"/repo","agent_id":"abc123"}"#),
            Some(Event {
                agent_id: "abc123".to_owned(),
                cwd: Some(PathBuf::from("/repo")),
            })
        );
        assert_eq!(
            parse_event(br#"{"cwd":"/repo","agent_id":"../agent-abc123"}"#),
            None
        );
        assert_eq!(parse_event(br#"{"cwd":"/repo"}"#), None);
        assert_eq!(parse_event(b"not json"), None);
    }

    #[test]
    fn test_candidate_paths_from_main_agent_and_sibling_worktrees() {
        let main = Path::new("/repo");
        let agent_wt = Path::new("/repo/.claude/worktrees/agent-abc123");
        let other = Path::new("/repo.worktrees/other");

        assert_eq!(
            candidate_paths(main, Some(main), "abc123"),
            vec![agent_wt.to_path_buf()]
        );

        assert_eq!(
            candidate_paths(agent_wt, Some(main), "abc123"),
            vec![
                agent_wt.join(".claude/worktrees/agent-abc123"),
                agent_wt.to_path_buf(),
            ]
        );

        assert_eq!(
            candidate_paths(other, Some(main), "abc123"),
            vec![
                other.join(".claude/worktrees/agent-abc123"),
                agent_wt.to_path_buf(),
            ]
        );
    }

    #[test]
    fn test_resolve_agent_worktree_requires_registered_worktree() {
        let agent_wt = "/repo/.claude/worktrees/agent-abc123";
        let registered = vec![locked(
            agent_wt,
            "claude agent agent-abc123 (pid 42 start 2026-12-13T09:00:00Z)",
        )];

        let hit = candidate_paths(Path::new("/repo"), Some(Path::new("/repo")), "abc123");
        assert_eq!(
            resolve_agent_worktree(&hit, &registered).map(|w| w.path.as_path()),
            Some(Path::new(agent_wt))
        );

        let miss = candidate_paths(Path::new("/repo"), Some(Path::new("/repo")), "def456");
        assert_eq!(resolve_agent_worktree(&miss, &registered), None);
    }

    #[test]
    fn test_decide_unlock_respects_claude_agent_ownership() {
        let ours = locked(
            "/repo/.claude/worktrees/agent-abc123",
            "claude agent agent-abc123 (pid 42 start 2026-12-13T09:00:00Z)",
        );
        assert!(matches!(
            decide_unlock(&ours, "abc123"),
            ReleaseDecision::Unlock(_)
        ));
        assert!(matches!(
            decide_unlock(&ours, "other999"),
            ReleaseDecision::KeptOtherLock(_)
        ));

        let human = locked(
            "/repo/.claude/worktrees/agent-abc123",
            "alice since 2026-12-13T09:00:00Z",
        );
        assert!(matches!(
            decide_unlock(&human, "abc123"),
            ReleaseDecision::KeptOtherLock(_)
        ));

        let free = unlocked("/repo/.claude/worktrees/agent-abc123");
        assert_eq!(
            decide_unlock(&free, "abc123"),
            ReleaseDecision::AlreadyUnlocked
        );
    }
}
