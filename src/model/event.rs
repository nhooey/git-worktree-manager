//! A line of a repository's log, `events.jsonl` in its state folder: JSON
//! Lines, for `jq`, appended one `write` at a time.

use std::path::PathBuf;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::model::Oid;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// When it was written.
    pub time: Timestamp,
    /// The process that wrote it.
    pub pid: u32,
    #[serde(flatten)]
    pub kind: EventKind,
}

/// What happened, tagged `"event"` in the line.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "kebab-case")]
pub enum EventKind {
    /// A ref git changed, as the reference-transaction hook saw it
    /// committed. A null `old` is a creation, a null `new` a deletion.
    Ref {
        #[serde(rename = "ref")]
        reference: String,
        old: Oid,
        new: Oid,
    },
    /// A branch's tip archived into the backup.
    Archived {
        branch: String,
        tip: Oid,
        /// The archive ref written.
        #[serde(rename = "ref")]
        reference: String,
        /// Why, when `finish --abandon --reason` gave one.
        reason: Option<String>,
    },
    /// A checkout git ran `post-checkout` for.
    Checkout {
        worktree: PathBuf,
        old: Oid,
        new: Oid,
        flag: String,
        branch: Option<String>,
    },
    /// A linked worktree created by `git worktree add`, seen by
    /// `post-checkout` with a null `old` in a linked worktree.
    WorktreeAdd {
        worktree: PathBuf,
        branch: Option<String>,
        new: Oid,
    },
    /// A commit replaced by `git commit --amend` or `git rebase`, as
    /// `post-rewrite` saw it.
    Rewrite { cause: String, old: Oid, new: Oid },
    /// A worktree created and locked by `new`.
    WorktreeNew {
        worktree: PathBuf,
        branch: String,
        from: String,
        reason: String,
    },
    /// A worktree locked by `claim`.
    Lock { worktree: PathBuf, reason: String },
    /// A worktree unlocked by `release` or `finish`.
    LockRelease {
        worktree: PathBuf,
        previous_reason: Option<String>,
        /// Who released the lock, when `--by` named a caller such as a hook.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        by: Option<String>,
    },
    /// A branch recreated by `recover`.
    Recover {
        branch: String,
        tip: Oid,
        source: String,
        #[serde(rename = "ref", skip_serializing_if = "Option::is_none")]
        reference: Option<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_a_ref_line() {
        let event = Event {
            time: "2026-11-19T09:12:00Z".parse().expect("a time"),
            pid: 42,
            kind: EventKind::Ref {
                reference: "refs/heads/fix".to_owned(),
                old: Oid::from_hex(&"0".repeat(40)).expect("null"),
                new: Oid::from_hex(&"b".repeat(40)).expect("an object name"),
            },
        };
        let line = serde_json::to_string(&event).expect("serialisable");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&line).expect("JSON"),
            serde_json::json!({
                "time": "2026-11-19T09:12:00Z",
                "pid": 42,
                "event": "ref",
                "ref": "refs/heads/fix",
                "old": "0".repeat(40),
                "new": "b".repeat(40),
            })
        );
        assert_eq!(
            serde_json::from_str::<Event>(&line).expect("readable"),
            event
        );
    }

    #[test]
    fn test_checkout_worktree_add_and_rewrite_round_trip() {
        let time: Timestamp = "2026-11-19T09:12:00Z".parse().expect("a time");
        let a = Oid::from_hex(&"a".repeat(40)).expect("oid a");
        let b = Oid::from_hex(&"b".repeat(40)).expect("oid b");
        let events = [
            Event {
                time,
                pid: 42,
                kind: EventKind::Checkout {
                    worktree: PathBuf::from("/src/app"),
                    old: a,
                    new: b,
                    flag: "1".to_owned(),
                    branch: Some("main".to_owned()),
                },
            },
            Event {
                time,
                pid: 42,
                kind: EventKind::WorktreeAdd {
                    worktree: PathBuf::from("/src/app.worktrees/fix"),
                    branch: Some("fix".to_owned()),
                    new: b,
                },
            },
            Event {
                time,
                pid: 42,
                kind: EventKind::Rewrite {
                    cause: "amend".to_owned(),
                    old: a,
                    new: b,
                },
            },
        ];
        for event in events {
            let line = serde_json::to_string(&event).expect("serialisable");
            assert_eq!(
                serde_json::from_str::<Event>(&line).expect("readable"),
                event
            );
        }
    }
}
