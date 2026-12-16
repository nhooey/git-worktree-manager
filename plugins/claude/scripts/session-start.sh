#!/usr/bin/env bash
# SessionStart: surface the last sweep's attention notice once a day per
# repository.
#
# Calls `git-worktree-manager sweep --notice --repository <cwd>`, which reads
# the repository's `last-sweep.json` without scanning git or starting a sweep.
# When it prints a notice, the hook prints that line to stdout for Claude Code
# to inject into session context and records today's date so the same
# repository is not reported again until the next day.
#
# Does nothing and prints nothing when `git-worktree-manager` isn't on the
# PATH, and always exits 0; failures go to
# ~/.local/state/git-worktree-manager/hooks.log.

command -v git-worktree-manager >/dev/null 2>&1 || exit 0

hook_name=SessionStart
# shellcheck source=hook-lib.sh
. "$(dirname -- "${BASH_SOURCE[0]}")/hook-lib.sh"

read_event
cwd=$(event_field cwd)
[ -n "$cwd" ] || cwd=$PWD

common=$("$WT_GIT" -C "$cwd" rev-parse --path-format=absolute --git-common-dir 2>/dev/null) || exit 0
[ -n "$common" ] || exit 0
common_phys=$(physical "$common") || common_phys=$common
key=$(printf '%s' "$common_phys" | cksum | awk '{print $1}')

today=$(date +%Y-%m-%d)
stamp_dir="$state_dir/session-notice"
stamp="$stamp_dir/$key.reported"
if [ -f "$stamp" ] && [ "$(cat "$stamp" 2>/dev/null)" = "$today" ]; then
  exit 0
fi

out=$(mktemp "${TMPDIR:-/tmp}/git-worktree-manager-hook.XXXXXX" 2>/dev/null) || {
  log "could not create temporary file"
  exit 0
}
err=$(mktemp "${TMPDIR:-/tmp}/git-worktree-manager-hook.XXXXXX" 2>/dev/null) || {
  rm -f "$out" 2>/dev/null || true
  log "could not create temporary file"
  exit 0
}
git-worktree-manager sweep --notice --repository "$cwd" >"$out" 2>"$err" </dev/null
status=$?
if [ "$status" -ne 0 ]; then
  detail=$(tail -n 5 "$err" 2>/dev/null | tr '\n' ' ')
  log "git-worktree-manager sweep --notice in $cwd failed ($status): $detail"
else
  said=$(cat "$out" 2>/dev/null)
  if [ -n "$said" ]; then
    printf '%s\n' "$said"
    if mkdir -p "$stamp_dir" 2>/dev/null; then
      printf '%s\n' "$today" >"$stamp" 2>/dev/null || log "could not write $stamp"
    else
      log "could not create $stamp_dir"
    fi
  fi
fi
rm -f "$out" "$err" 2>/dev/null || true
exit 0
