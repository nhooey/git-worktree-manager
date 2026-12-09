#!/usr/bin/env bats
# Tests of the Claude Code plugin's two hook scripts and its manifest.
#
# Runs against $PLUGIN_ROOT (default: this repository's plugin/) with a stub
# `git-worktree-manager` on PATH over temporary git repositories.

setup() {
  REPO_ROOT=$(cd -- "$BATS_TEST_DIRNAME/../.." && pwd -P)
  PLUGIN_ROOT=${PLUGIN_ROOT:-"$REPO_ROOT/plugin"}

  T=$(mktemp -d "${TMPDIR:-/tmp}/gwm-hooks-test.XXXXXX")
  T=$(cd -P -- "$T" && pwd -P)

  export HOME="$T/home"
  export XDG_STATE_HOME="$T/state"
  export XDG_CONFIG_HOME="$T/config"
  mkdir -p "$HOME" "$XDG_STATE_HOME" "$XDG_CONFIG_HOME" "$T/bin"

  export STUB_LOG="$T/stub.log"
  export HOOK_LOG="$XDG_STATE_HOME/git-worktree-manager/hooks.log"

  cat >"$T/bin/git-worktree-manager" <<'STUB'
#!/usr/bin/env bash
printf '%s | %s\n' "$(pwd -P)" "$*" >>"$STUB_LOG"
if [ -n "${STUB_EXIT:-}" ] && [ "$STUB_EXIT" -ne 0 ]; then
  printf 'git-worktree-manager: stub failure\n' >&2
  exit "$STUB_EXIT"
fi
if [ -n "${STUB_STDOUT:-}" ]; then
  printf '%s\n' "$STUB_STDOUT"
fi
exit 0
STUB
  chmod u+x "$T/bin/git-worktree-manager"

  ORIG_PATH="$PATH"
  export PATH="$T/bin:$PATH"

  export GIT_AUTHOR_NAME="Test"
  export GIT_AUTHOR_EMAIL="test@example.com"
  export GIT_COMMITTER_NAME="Test"
  export GIT_COMMITTER_EMAIL="test@example.com"

  REPO="$T/repo"
  git init -q -b main "$REPO"
  git -C "$REPO" commit -q --allow-empty -m "init"

  AGENT="abc123"
  AGENT_WT="$REPO/.claude/worktrees/agent-$AGENT"
  mkdir -p "$REPO/.claude/worktrees"
  git -C "$REPO" worktree add -q -b "agent-$AGENT" "$AGENT_WT"
}

teardown() {
  rm -rf "$T"
}

hook() {
  local script=$1 payload=$2
  run bash "$PLUGIN_ROOT/scripts/$script" <<<"$payload"
}

# Manifest and hooks.json -----------------------------------------------------

@test "manifest and hooks.json are valid and wire PreToolUse, SessionStart, and SubagentStop" {
  jq -e '.name == "git-worktree-manager-hooks" and (.version | length > 0)' \
    "$PLUGIN_ROOT/.claude-plugin/plugin.json" >/dev/null

  jq -e '(.hooks | keys | sort) == ["PreToolUse", "SessionStart", "SubagentStop"]' \
    "$PLUGIN_ROOT/hooks/hooks.json" >/dev/null

  jq -e '.hooks.PreToolUse[0].matcher == "Bash"' \
    "$PLUGIN_ROOT/hooks/hooks.json" >/dev/null

  jq -e '.hooks.SubagentStop[0].hooks[0].async == true' \
    "$PLUGIN_ROOT/hooks/hooks.json" >/dev/null

  for script in disk-floor.sh session-start.sh subagent-stop.sh hook-lib.sh; do
    test -f "$PLUGIN_ROOT/scripts/$script"
  done
  test -f "$PLUGIN_ROOT/build-launchers.txt"
}

# Missing program -------------------------------------------------------------

@test "both hooks are silent no-ops when git-worktree-manager is not on PATH" {
  PATH="$ORIG_PATH"
  # Ensure git-worktree-manager is genuinely absent even if installed on the host.
  local clean_bin="$T/clean-bin"
  mkdir -p "$clean_bin"
  for tool in bash cat cksum awk date dirname git jq mkdir mktemp pwd rm sed tail tr basename head; do
    local found
    found=$(command -v "$tool" 2>/dev/null || true)
    [ -n "$found" ] && ln -sf "$found" "$clean_bin/$tool"
  done
  PATH="$clean_bin"

  hook subagent-stop.sh "{\"cwd\": \"$REPO\", \"agent_id\": \"$AGENT\"}"
  [ "$status" -eq 0 ]
  [ -z "$output" ]

  hook session-start.sh "{\"cwd\": \"$REPO\"}"
  [ "$status" -eq 0 ]
  [ -z "$output" ]

  [ ! -e "$STUB_LOG" ]
  [ ! -e "$HOOK_LOG" ]
}

# SubagentStop ----------------------------------------------------------------

@test "SubagentStop: releases the agent's derived worktree with --if-claude-agent and --by" {
  hook subagent-stop.sh "{\"cwd\": \"$REPO\", \"agent_id\": \"$AGENT\"}"
  [ "$status" -eq 0 ]
  [ -z "$output" ]
  [ "$(cat "$STUB_LOG")" = "$AGENT_WT | release --if-claude-agent $AGENT --by SubagentStop" ]
  [ ! -e "$HOOK_LOG" ]
}

@test "SubagentStop: matches from the agent's own worktree and from another linked worktree" {
  hook subagent-stop.sh "{\"cwd\": \"$AGENT_WT\", \"agent_id\": \"$AGENT\"}"
  [ "$status" -eq 0 ]
  git -C "$REPO" worktree add -q -b other "$T/other"
  hook subagent-stop.sh "{\"cwd\": \"$T/other\", \"agent_id\": \"$AGENT\"}"
  [ "$status" -eq 0 ]
  [ "$(grep -cxF "$AGENT_WT | release --if-claude-agent $AGENT --by SubagentStop" "$STUB_LOG")" -eq 2 ]
}

@test "SubagentStop: a subagent without a worktree of its own matches nothing" {
  hook subagent-stop.sh "{\"cwd\": \"$REPO\", \"agent_id\": \"def456\"}"
  [ "$status" -eq 0 ]
  [ -z "$output" ]
  [ ! -e "$STUB_LOG" ]
}

@test "SubagentStop: a folder named like the worktree that git does not list matches nothing" {
  mkdir -p "$REPO/.claude/worktrees/agent-def456"
  hook subagent-stop.sh "{\"cwd\": \"$REPO\", \"agent_id\": \"def456\"}"
  [ "$status" -eq 0 ]
  [ -z "$output" ]
  [ ! -e "$STUB_LOG" ]
}

@test "SubagentStop: invalid agent_id or malformed JSON is ignored silently" {
  hook subagent-stop.sh "{\"cwd\": \"$REPO\", \"agent_id\": \"../agent-$AGENT\"}"
  [ "$status" -eq 0 ]
  hook subagent-stop.sh "{\"cwd\": \"$REPO\"}"
  [ "$status" -eq 0 ]
  hook subagent-stop.sh 'not json'
  [ "$status" -eq 0 ]
  [ ! -e "$STUB_LOG" ]
}

@test "SubagentStop: exits 0, stays silent, and logs when git-worktree-manager fails" {
  export STUB_EXIT=1
  hook subagent-stop.sh "{\"cwd\": \"$REPO\", \"agent_id\": \"$AGENT\"}"
  [ "$status" -eq 0 ]
  [ -z "$output" ]
  grep -q "SubagentStop: git-worktree-manager release in $AGENT_WT failed (1): git-worktree-manager: stub failure" "$HOOK_LOG"
}

# SessionStart ----------------------------------------------------------------

@test "SessionStart: emits one attention line once per day per repository" {
  export STUB_STDOUT="repo: 2 landed worktrees locked over a day. Run git-worktree-manager status."

  hook session-start.sh "{\"cwd\": \"$REPO\"}"
  [ "$status" -eq 0 ]
  [ "$output" = "$STUB_STDOUT" ]

  # Second call the same day from the same repo (even from a linked worktree) emits nothing.
  hook session-start.sh "{\"cwd\": \"$AGENT_WT\"}"
  [ "$status" -eq 0 ]
  [ -z "$output" ]
  [ "$(wc -l <"$STUB_LOG" | tr -d ' ')" -eq 1 ]

  # A different repository still emits its notice the same day.
  local repo2="$T/repo2"
  git init -q -b main "$repo2"
  git -C "$repo2" commit -q --allow-empty -m "init"
  hook session-start.sh "{\"cwd\": \"$repo2\"}"
  [ "$status" -eq 0 ]
  [ "$output" = "$STUB_STDOUT" ]
  [ "$(wc -l <"$STUB_LOG" | tr -d ' ')" -eq 2 ]
}

@test "SessionStart: emits nothing and writes no stamp when nothing needs attention" {
  hook session-start.sh "{\"cwd\": \"$REPO\"}"
  [ "$status" -eq 0 ]
  [ -z "$output" ]

  # Once an attention item appears later the same day, it is still shown.
  export STUB_STDOUT="repo: 1 landed worktree locked over a day. Run git-worktree-manager status."
  hook session-start.sh "{\"cwd\": \"$REPO\"}"
  [ "$status" -eq 0 ]
  [ "$output" = "$STUB_STDOUT" ]
}

@test "SessionStart: does nothing outside a git repository" {
  mkdir -p "$T/plain"
  export STUB_STDOUT="should not print"
  hook session-start.sh "{\"cwd\": \"$T/plain\"}"
  [ "$status" -eq 0 ]
  [ -z "$output" ]
  [ ! -e "$STUB_LOG" ]
}

@test "SessionStart: exits 0, emits nothing, and logs when git-worktree-manager fails" {
  export STUB_EXIT=1
  hook session-start.sh "{\"cwd\": \"$REPO\"}"
  [ "$status" -eq 0 ]
  [ -z "$output" ]
  grep -q "SessionStart: git-worktree-manager sweep --notice in $REPO failed (1): git-worktree-manager: stub failure" "$HOOK_LOG"
}
