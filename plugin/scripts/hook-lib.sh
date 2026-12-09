# shellcheck shell=bash
# What the plugin's hook scripts share: reading the event, logging failures,
# and verifying worktree paths against git.
#
# Sourced by each hook after it has checked that `git-worktree-manager` is on
# the PATH. Written for bash 3.2 (macOS /bin/bash): no associative arrays,
# no mapfile.

# The Nix package replaces these two with store paths.
WT_JQ=jq
WT_GIT=git

hook_name=${hook_name:-hook}
state_dir="${XDG_STATE_HOME:-$HOME/.local/state}/git-worktree-manager"

# One line in ~/.local/state/git-worktree-manager/hooks.log; never fails the hook.
log() {
  mkdir -p "$state_dir" 2>/dev/null || return 0
  printf '%s %s: %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$hook_name" "$*" \
    >>"$state_dir/hooks.log" 2>/dev/null || true
}

# The event's JSON, read once from stdin.
event=
read_event() {
  event=$(cat 2>/dev/null) || event=
}

# One string field of the event, empty when missing or when jq can't read it.
event_field() {
  # shellcheck disable=SC2016 # a jq program, not shell
  printf '%s' "$event" | "$WT_JQ" -r --arg k "$1" '.[$k] // empty | strings' 2>/dev/null || true
}

# A directory's physical path, or nothing when it doesn't exist.
physical() {
  (cd -P -- "$1" 2>/dev/null && pwd -P)
}

# The worktree paths `git worktree list --porcelain` prints, main checkout first.
listed_worktrees() {
  "$WT_GIT" -C "$1" worktree list --porcelain 2>/dev/null | sed -n 's/^worktree //p'
}

# The listed path of the worktree at $2 in the repository at $1, compared by
# physical path; nothing when git doesn't list it.
listed_as() {
  local want listed
  want=$(physical "$2") || return 1
  [ -n "$want" ] || return 1
  while IFS= read -r listed; do
    if [ "$(physical "$listed")" = "$want" ]; then
      printf '%s\n' "$listed"
      return 0
    fi
  done <<EOF
$(listed_worktrees "$1")
EOF
  return 1
}
