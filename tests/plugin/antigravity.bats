#!/usr/bin/env bats
# Tests of the built Antigravity plugin's manifest, hooks.json, layout, and
# wired PreToolUse hook command.

@test "plugin directory contains no symlinks" {
  run find "$PLUGIN_ROOT" -type l
  [ "$status" -eq 0 ]
  [ -z "$output" ]
}

@test "plugin.json has expected name and version" {
  run jq -e --arg version "$EXPECTED_VERSION" \
    '.name == "git-worktree-manager" and .version == $version' \
    "$PLUGIN_ROOT/plugin.json"
  [ "$status" -eq 0 ]
}

@test "hooks.json wires PreToolUse matcher under a plugin-scoped hook name" {
  run jq -e 'has("hooks") | not' "$PLUGIN_ROOT/hooks.json"
  [ "$status" -eq 0 ]

  run jq -e \
    '.["git-worktree-manager"].PreToolUse[0].matcher == "write_file|edit_file|read_file|write_to_file|replace_file_content|multi_replace_file_content|view_file"' \
    "$PLUGIN_ROOT/hooks.json"
  [ "$status" -eq 0 ]

  run jq -r '.["git-worktree-manager"].PreToolUse[0].hooks[0].command' "$PLUGIN_ROOT/hooks.json"
  [ "$status" -eq 0 ]
  [ "$output" = "$EXPECTED_BIN hook pre-tool-use" ]

  run grep -q '@gitWorktreeManager@' "$PLUGIN_ROOT/hooks.json"
  [ "$status" -ne 0 ]
}

@test "wired hook command passes through non-file tool calls" {
  cmd=$(jq -r '.["git-worktree-manager"].PreToolUse[0].hooks[0].command' "$PLUGIN_ROOT/hooks.json")
  run bash -c "$cmd < \"\$1\"" -- "$DENY_FIXTURE"
  [ "$status" -eq 0 ]
  [ -z "$output" ]
}
