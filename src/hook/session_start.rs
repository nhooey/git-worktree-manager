//! Agent `SessionStart` hook: pure payload parsing, daily-stamp checking,
//! and wire-envelope encoding for per-repository sweep attention notices.

use std::path::{Path, PathBuf};

use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::hook::envelope::{
    EnvelopeStyle, SessionStartPayload, encode_session_start_context, parse_session_start,
};
use crate::system::Failure;

/// Parses a `SessionStart` stdin payload.
pub fn parse_event(input: &[u8]) -> Option<SessionStartPayload> {
    parse_session_start(input)
}

/// Resolves the directory to inspect for a repository: payload `cwd`, else
/// the first `workspacePaths` entry, else the process's `current_dir`.
pub fn target_dir<'a>(payload: &'a SessionStartPayload, current_dir: &'a Path) -> &'a Path {
    payload
        .cwd
        .as_deref()
        .or_else(|| payload.workspace_paths.first().map(PathBuf::as_path))
        .unwrap_or(current_dir)
}

/// Local calendar date (`YYYY-MM-DD`) used to rate-limit notices to once per
/// day per repository.
pub fn today_date(now: Timestamp, zone: &TimeZone) -> String {
    now.to_zoned(zone.clone()).date().to_string()
}

/// Whether `stamp_bytes` records that the repository already emitted a notice
/// on `today`.
pub fn already_reported(stamp_bytes: Option<&[u8]>, today: &str) -> bool {
    stamp_bytes
        .and_then(|bytes| std::str::from_utf8(bytes).ok())
        .is_some_and(|text| text.trim() == today)
}

/// Encodes an attention notice (stripping any trailing line breaks) into the
/// canonical `SessionStart` wire envelope for `style`.
pub fn encode_notice(style: EnvelopeStyle, notice: &str) -> Result<String, Failure> {
    let trimmed = notice.trim_end_matches(['\r', '\n']);
    encode_session_start_context(style, trimmed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_target_dir_precedence() {
        let current = Path::new("/fallback");

        let with_cwd = SessionStartPayload {
            style: EnvelopeStyle::AntigravityProtoJson,
            cwd: Some(PathBuf::from("/from-cwd")),
            workspace_paths: vec![PathBuf::from("/from-ws")],
            source: None,
        };
        assert_eq!(target_dir(&with_cwd, current), Path::new("/from-cwd"));

        let with_ws = SessionStartPayload {
            style: EnvelopeStyle::AntigravityProtoJson,
            cwd: None,
            workspace_paths: vec![PathBuf::from("/from-ws")],
            source: None,
        };
        assert_eq!(target_dir(&with_ws, current), Path::new("/from-ws"));

        let empty = SessionStartPayload {
            style: EnvelopeStyle::ClaudeHookSpecific,
            cwd: None,
            workspace_paths: Vec::new(),
            source: None,
        };
        assert_eq!(target_dir(&empty, current), current);
    }

    #[test]
    fn test_today_date_uses_local_timezone() {
        let now: Timestamp = "2026-12-13T23:30:00Z".parse().expect("ts");
        assert_eq!(today_date(now, &TimeZone::UTC), "2026-12-13");
        let plus_two = TimeZone::fixed(jiff::tz::offset(2));
        assert_eq!(today_date(now, &plus_two), "2026-12-14");
    }

    #[test]
    fn test_already_reported_checks_trimmed_date() {
        assert!(already_reported(Some(b"2026-12-13\n"), "2026-12-13"));
        assert!(already_reported(Some(b"2026-12-13"), "2026-12-13"));
        assert!(!already_reported(Some(b"2026-12-12\n"), "2026-12-13"));
        assert!(!already_reported(None, "2026-12-13"));
        assert!(!already_reported(Some(&[0xff, 0xfe]), "2026-12-13"));
    }

    #[test]
    fn test_encode_notice_trims_trailing_newline() {
        let encoded = encode_notice(
            EnvelopeStyle::ClaudeHookSpecific,
            "repo: 1 broken worktree. Run git-worktree-manager status.\n",
        )
        .expect("encodes");
        let value: serde_json::Value = serde_json::from_str(&encoded).expect("json");
        assert_eq!(value["hookSpecificOutput"]["hookEventName"], "SessionStart");
        assert_eq!(
            value["hookSpecificOutput"]["additionalContext"],
            "repo: 1 broken worktree. Run git-worktree-manager status."
        );
    }
}
