#!/usr/bin/env bash
# SubagentStop: release a stopped subagent's own worktree lock.
#
# Claude Code names a subagent's worktree `agent-<agent_id>` under the
# checkout's `.claude/worktrees/`. The hook looks there under the event's
# checkout and under the main checkout (and checks if the event's checkout is
# that worktree itself), acting only on a path `git worktree list --porcelain`
# lists. It runs `git-worktree-manager release --if-claude-agent <agent_id>
# --by SubagentStop` inside that worktree, so human locks and already-released
# worktrees are left alone.
#
# Does nothing and prints nothing when `git-worktree-manager` isn't on the
# PATH, and always exits 0; failures go to
# ~/.local/state/git-worktree-manager/hooks.log.

command -v git-worktree-manager >/dev/null 2>&1 || exit 0

hook_name=SubagentStop
# shellcheck source=hook-lib.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/hook-lib.sh"

read_event
agent_id=$(event_field agent_id)
cwd=$(event_field cwd)
[ -n "$cwd" ] || cwd=$PWD

# An id with anything but these characters isn't one Claude Code makes.
case $agent_id in
'' | *[!A-Za-z0-9_-]*) exit 0 ;;
esac

top=$("$WT_GIT" -C "$cwd" rev-parse --show-toplevel 2>/dev/null) || exit 0
main=$(listed_worktrees "$cwd" | head -n 1)
name=".claude/worktrees/agent-$agent_id"

path=
for checkout in "$top" "$main"; do
  [ -n "$checkout" ] || continue
  if path=$(listed_as "$cwd" "$checkout/$name"); then
    break
  fi
  path=
done
# The event's cwd may be the agent's worktree itself.
if [ -z "$path" ] && [ "$(basename -- "$top")" = "agent-$agent_id" ]; then
  path=$(listed_as "$cwd" "$top") || path=
fi
[ -n "$path" ] || exit 0

out=$(mktemp "${TMPDIR:-/tmp}/git-worktree-manager-hook.XXXXXX" 2>/dev/null) || {
  log "could not create temporary file"
  exit 0
}
(
  cd -- "$path" &&
    git-worktree-manager release --if-claude-agent "$agent_id" --by SubagentStop
) >"$out" 2>&1 </dev/null
status=$?
if [ "$status" -ne 0 ]; then
  detail=$(tail -n 5 "$out" 2>/dev/null | tr '\n' ' ')
  log "git-worktree-manager release in $path failed ($status): $detail"
fi
rm -f "$out" 2>/dev/null || true
exit 0
