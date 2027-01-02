//! Wire envelopes for coding-agent lifecycle hooks aligned to
//! `agent-harness-specs` (`canonical/lifecycle.yaml`,
//! `harnesses/claude-code/lifecycle.yaml`, and
//! `harnesses/antigravity-cli/lifecycle.yaml`).

use std::path::PathBuf;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::system::Failure;
use crate::time::to_second;

/// Canonical hook event names in `agent-harness-specs`.
pub const PRE_TOOL_USE_EVENT: &str = "PreToolUse";
pub const SESSION_START_EVENT: &str = "SessionStart";
pub const SUBAGENT_STOP_EVENT: &str = "SubagentStop";

/// Wire-schema family selected from the inbound hook payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EnvelopeStyle {
    /// Antigravity CLI `antigravity_protojson` camelCase envelope.
    AntigravityProtoJson,
    /// Claude Code and Codex `claude_hook_specific` envelope.
    ClaudeHookSpecific,
}

/// Parsed `PreToolUse` wire payload normalized across supported harnesses.
#[derive(Clone, Debug, PartialEq)]
pub struct PreToolUsePayload {
    pub style: EnvelopeStyle,
    pub tool_name: String,
    pub tool_args: Value,
    pub workspace_paths: Vec<PathBuf>,
    pub cwd: Option<PathBuf>,
}

/// Parsed `SessionStart` wire payload normalized across supported harnesses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionStartPayload {
    pub style: EnvelopeStyle,
    pub cwd: Option<PathBuf>,
    pub workspace_paths: Vec<PathBuf>,
    pub source: Option<String>,
}

/// Parsed `SubagentStop` wire payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubagentStopPayload {
    pub agent_id: String,
    pub cwd: Option<PathBuf>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct RawPreToolUse {
    #[serde(default, rename = "hookEventName")]
    antigravity_event_name: Option<String>,
    #[serde(default, rename = "hook_event_name")]
    claude_event_name: Option<String>,
    #[serde(default, rename = "workspacePaths")]
    workspace_paths: Vec<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default, rename = "toolCall")]
    tool_call: Option<RawAntigravityToolCall>,
    #[serde(default)]
    tool_name: Option<String>,
    #[serde(default)]
    tool_input: Option<Value>,
}

#[derive(Clone, Debug, Deserialize)]
struct RawAntigravityToolCall {
    #[serde(default)]
    name: String,
    #[serde(default)]
    args: Value,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct RawSessionStart {
    #[serde(default, rename = "hookEventName")]
    antigravity_event_name: Option<String>,
    #[serde(default, rename = "hook_event_name")]
    claude_event_name: Option<String>,
    #[serde(default, rename = "conversationId")]
    conversation_id: Option<String>,
    #[serde(default, rename = "rootConversationId")]
    root_conversation_id: Option<String>,
    #[serde(default, rename = "transcriptPath")]
    transcript_path_camel: Option<String>,
    #[serde(default, rename = "workspacePaths")]
    workspace_paths: Option<Vec<String>>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    source: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
struct RawSubagentStop {
    #[serde(default, rename = "hook_event_name")]
    hook_event_name: Option<String>,
    #[serde(default)]
    agent_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
}

#[derive(Serialize)]
struct AntigravityPreToolUseOutput {
    decision: &'static str,
}

#[derive(Serialize)]
struct ClaudeHookSpecificEnvelope<T: Serialize> {
    #[serde(rename = "hookSpecificOutput")]
    hook_specific_output: T,
}

#[derive(Serialize)]
struct ClaudePreToolUseAllow {
    #[serde(rename = "hookEventName")]
    hook_event_name: &'static str,
    #[serde(rename = "permissionDecision")]
    permission_decision: &'static str,
}

#[derive(Serialize)]
struct ClaudeSessionStartContext<'a> {
    #[serde(rename = "hookEventName")]
    hook_event_name: &'static str,
    #[serde(rename = "additionalContext")]
    additional_context: &'a str,
}

#[derive(Serialize)]
struct AntigravitySessionStartOutput<'a> {
    #[serde(rename = "injectSteps")]
    inject_steps: [AntigravityInjectStep<'a>; 1],
}

#[derive(Serialize)]
struct AntigravityInjectStep<'a> {
    #[serde(rename = "systemMessage")]
    system_message: AntigravitySystemMessage<'a>,
}

#[derive(Serialize)]
struct AntigravitySystemMessage<'a> {
    #[serde(rename = "systemMessage")]
    system_message: &'a str,
}

fn non_empty_path(raw: Option<String>) -> Option<PathBuf> {
    raw.filter(|value| !value.is_empty()).map(PathBuf::from)
}

fn non_empty_paths(raw: Vec<String>) -> Vec<PathBuf> {
    raw.into_iter()
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .collect()
}

fn event_matches(raw: Option<&str>, expected: &str) -> bool {
    raw.is_none_or(|name| name == expected)
}

/// Parses a `PreToolUse` stdin payload in either `antigravity_protojson` or
/// `claude_hook_specific` shape. Returns `None` on malformed JSON, mismatched
/// event names, or missing tool-call fields.
pub fn parse_pre_tool_use(input: &[u8]) -> Option<PreToolUsePayload> {
    let raw: RawPreToolUse = serde_json::from_slice(input).ok()?;
    let cwd = non_empty_path(raw.cwd);

    if let Some(tool_call) = raw.tool_call {
        if !event_matches(raw.antigravity_event_name.as_deref(), PRE_TOOL_USE_EVENT) {
            return None;
        }
        return Some(PreToolUsePayload {
            style: EnvelopeStyle::AntigravityProtoJson,
            tool_name: tool_call.name,
            tool_args: tool_call.args,
            workspace_paths: non_empty_paths(raw.workspace_paths),
            cwd,
        });
    }

    if let Some(tool_name) = raw.tool_name {
        if !event_matches(raw.claude_event_name.as_deref(), PRE_TOOL_USE_EVENT) {
            return None;
        }
        return Some(PreToolUsePayload {
            style: EnvelopeStyle::ClaudeHookSpecific,
            tool_name,
            tool_args: raw.tool_input.unwrap_or(Value::Null),
            workspace_paths: Vec::new(),
            cwd,
        });
    }

    None
}

/// Serializes an `allow` decision for `PreToolUse` in `style`'s canonical
/// wire schema, terminated by a single newline.
pub fn encode_pre_tool_use_allow(style: EnvelopeStyle) -> Result<String, Failure> {
    let json = match style {
        EnvelopeStyle::AntigravityProtoJson => {
            serde_json::to_string(&AntigravityPreToolUseOutput { decision: "allow" })
        }
        EnvelopeStyle::ClaudeHookSpecific => serde_json::to_string(&ClaudeHookSpecificEnvelope {
            hook_specific_output: ClaudePreToolUseAllow {
                hook_event_name: PRE_TOOL_USE_EVENT,
                permission_decision: "allow",
            },
        }),
    }
    .map_err(|error| Failure::step_failed(format!("JSON: {error}")))?;
    Ok(format!("{json}\n"))
}

/// Parses a `SessionStart` stdin payload in either `claude_hook_specific` or
/// `antigravity_protojson` shape.
///
/// Empty or whitespace-only stdin defaults to `ClaudeHookSpecific` with no
/// explicit `cwd`. Non-empty malformed JSON or a mismatched event name returns
/// `None` so callers fail open silently.
pub fn parse_session_start(input: &[u8]) -> Option<SessionStartPayload> {
    if input.iter().all(u8::is_ascii_whitespace) {
        return Some(SessionStartPayload {
            style: EnvelopeStyle::ClaudeHookSpecific,
            cwd: None,
            workspace_paths: Vec::new(),
            source: None,
        });
    }
    let raw: RawSessionStart = serde_json::from_slice(input).ok()?;
    let has_antigravity_fields = raw.antigravity_event_name.is_some()
        || raw.conversation_id.is_some()
        || raw.root_conversation_id.is_some()
        || raw.transcript_path_camel.is_some()
        || raw.workspace_paths.is_some();
    let has_claude_fields = raw.claude_event_name.is_some() || raw.session_id.is_some();
    let style = match (has_antigravity_fields, has_claude_fields) {
        (true, false) => EnvelopeStyle::AntigravityProtoJson,
        _ => EnvelopeStyle::ClaudeHookSpecific,
    };
    let event_name = match style {
        EnvelopeStyle::AntigravityProtoJson => raw.antigravity_event_name.as_deref(),
        EnvelopeStyle::ClaudeHookSpecific => raw.claude_event_name.as_deref(),
    };
    if !event_matches(event_name, SESSION_START_EVENT) {
        return None;
    }
    Some(SessionStartPayload {
        style,
        cwd: non_empty_path(raw.cwd),
        workspace_paths: non_empty_paths(raw.workspace_paths.unwrap_or_default()),
        source: raw.source.filter(|value| !value.is_empty()),
    })
}

/// Serializes `SessionStart` context injection in `style`'s canonical wire
/// schema, terminated by a single newline.
pub fn encode_session_start_context(
    style: EnvelopeStyle,
    context: &str,
) -> Result<String, Failure> {
    let json = match style {
        EnvelopeStyle::ClaudeHookSpecific => serde_json::to_string(&ClaudeHookSpecificEnvelope {
            hook_specific_output: ClaudeSessionStartContext {
                hook_event_name: SESSION_START_EVENT,
                additional_context: context,
            },
        }),
        EnvelopeStyle::AntigravityProtoJson => {
            serde_json::to_string(&AntigravitySessionStartOutput {
                inject_steps: [AntigravityInjectStep {
                    system_message: AntigravitySystemMessage {
                        system_message: context,
                    },
                }],
            })
        }
    }
    .map_err(|error| Failure::step_failed(format!("JSON: {error}")))?;
    Ok(format!("{json}\n"))
}

/// Parses a `SubagentStop` stdin payload. Returns `None` on malformed JSON, a
/// mismatched `hook_event_name`, or a missing/empty `agent_id`.
pub fn parse_subagent_stop(input: &[u8]) -> Option<SubagentStopPayload> {
    if input.iter().all(u8::is_ascii_whitespace) {
        return None;
    }
    let raw: RawSubagentStop = serde_json::from_slice(input).ok()?;
    if !event_matches(raw.hook_event_name.as_deref(), SUBAGENT_STOP_EVENT) {
        return None;
    }
    let agent_id = raw.agent_id.filter(|value| !value.is_empty())?;
    Some(SubagentStopPayload {
        agent_id,
        cwd: non_empty_path(raw.cwd),
    })
}

/// Formats one failure line for `${XDG_STATE_HOME:-~/.local/state}/git-worktree-manager/hooks.log`.
pub fn format_hook_log_line(now: Timestamp, hook_name: &str, detail: &str) -> String {
    let flattened: String = detail
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    format!("{} {hook_name}: {flattened}\n", to_second(now))
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn test_encode_pre_tool_use_allow_matches_agent_harness_specs() {
        let agy = encode_pre_tool_use_allow(EnvelopeStyle::AntigravityProtoJson)
            .expect("encodes antigravity");
        assert!(agy.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&agy).expect("json"),
            json!({"decision": "allow"})
        );

        let claude =
            encode_pre_tool_use_allow(EnvelopeStyle::ClaudeHookSpecific).expect("encodes claude");
        assert!(claude.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&claude).expect("json"),
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "PreToolUse",
                    "permissionDecision": "allow",
                }
            })
        );
    }

    #[test]
    fn test_encode_session_start_context_matches_agent_harness_specs() {
        let claude = encode_session_start_context(EnvelopeStyle::ClaudeHookSpecific, "notice text")
            .expect("encodes claude");
        assert!(claude.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&claude).expect("json"),
            json!({
                "hookSpecificOutput": {
                    "hookEventName": "SessionStart",
                    "additionalContext": "notice text",
                }
            })
        );

        let agy = encode_session_start_context(EnvelopeStyle::AntigravityProtoJson, "notice text")
            .expect("encodes antigravity");
        assert!(agy.ends_with('\n'));
        assert_eq!(
            serde_json::from_str::<Value>(&agy).expect("json"),
            json!({
                "injectSteps": [
                    {
                        "systemMessage": {
                            "systemMessage": "notice text",
                        }
                    }
                ]
            })
        );
    }

    #[test]
    fn test_parse_pre_tool_use_rejects_mismatched_event_name() {
        let agy_wrong = br#"{"hookEventName":"PostToolUse","cwd":"/repo","toolCall":{"name":"write_file","args":{"Path":"/repo.worktrees/a/f"}}}"#;
        assert_eq!(parse_pre_tool_use(agy_wrong), None);

        let claude_wrong = br#"{"hook_event_name":"PostToolUse","cwd":"/repo","tool_name":"Write","tool_input":{"file_path":"/repo.worktrees/a/f"}}"#;
        assert_eq!(parse_pre_tool_use(claude_wrong), None);
    }

    #[test]
    fn test_parse_session_start_detects_style_and_validates_event_name() {
        assert_eq!(
            parse_session_start(b"   \n"),
            Some(SessionStartPayload {
                style: EnvelopeStyle::ClaudeHookSpecific,
                cwd: None,
                workspace_paths: Vec::new(),
                source: None,
            })
        );

        let claude = parse_session_start(
            br#"{"session_id":"s1","hook_event_name":"SessionStart","source":"startup","cwd":"/repo"}"#,
        )
        .expect("parses claude");
        assert_eq!(claude.style, EnvelopeStyle::ClaudeHookSpecific);
        assert_eq!(claude.cwd, Some(PathBuf::from("/repo")));
        assert_eq!(claude.source.as_deref(), Some("startup"));

        let agy = parse_session_start(
            br#"{"conversationId":"c1","rootConversationId":"c1","hookEventName":"SessionStart","workspacePaths":["/repo"],"cwd":"/repo"}"#,
        )
        .expect("parses antigravity");
        assert_eq!(agy.style, EnvelopeStyle::AntigravityProtoJson);
        assert_eq!(agy.workspace_paths, vec![PathBuf::from("/repo")]);

        assert_eq!(
            parse_session_start(br#"{"hook_event_name":"SubagentStop","cwd":"/repo"}"#),
            None
        );
        assert_eq!(
            parse_session_start(br#"{"hookEventName":"Stop","conversationId":"c1"}"#),
            None
        );
        assert_eq!(parse_session_start(b"not json"), None);
    }

    #[test]
    fn test_parse_subagent_stop_validates_event_and_agent_id() {
        let parsed = parse_subagent_stop(
            br#"{"session_id":"s1","hook_event_name":"SubagentStop","agent_id":"abc123","cwd":"/repo"}"#,
        )
        .expect("parses");
        assert_eq!(parsed.agent_id, "abc123");
        assert_eq!(parsed.cwd, Some(PathBuf::from("/repo")));

        assert_eq!(
            parse_subagent_stop(br#"{"hook_event_name":"SessionStart","agent_id":"abc123"}"#),
            None
        );
        assert_eq!(parse_subagent_stop(br#"{"cwd":"/repo"}"#), None);
        assert_eq!(parse_subagent_stop(b""), None);
        assert_eq!(parse_subagent_stop(b"not json"), None);
    }

    #[test]
    fn test_format_hook_log_line_flattens_multiline_detail() {
        let now: Timestamp = "2026-12-13T09:12:34.567Z".parse().expect("ts");
        assert_eq!(
            format_hook_log_line(now, "SessionStart", "first line\n  second line\n"),
            "2026-12-13T09:12:34Z SessionStart: first line second line\n"
        );
    }
}
