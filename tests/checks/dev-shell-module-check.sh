#!/usr/bin/env bash
# shellcheck disable=SC2030,SC2031 # each subshell intentionally isolates PRJ_ROOT
set -euo pipefail

: "${REPORT_SHELL_HOOK:?}"
: "${APPLY_SHELL_HOOK:?}"
: "${CACHES_SHELL_HOOK:?}"
: "${TMPDIR:?}"
: "${out:?}"

export HOME="$TMPDIR/home"
export XDG_STATE_HOME="$TMPDIR/state"
export XDG_CACHE_HOME="$TMPDIR/cache"
export XDG_CONFIG_HOME="$TMPDIR/config"
mkdir -p "$HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" "$XDG_CONFIG_HOME"
export GIT_AUTHOR_NAME="Test"
export GIT_AUTHOR_EMAIL="test@example.com"
export GIT_COMMITTER_NAME="Test"
export GIT_COMMITTER_EMAIL="test@example.com"

file_mtime() {
  stat -c %Y "$1" 2>/dev/null || stat -f %m "$1"
}

wait_for_last_sweep() {
  for _ in $(seq 1 50); do
    if find "$XDG_STATE_HOME" -name last-sweep.json | grep -q .; then
      break
    fi
    sleep 0.1
  done
}

git init --bare -b main "$TMPDIR/remote.git"
git clone "$TMPDIR/remote.git" "$TMPDIR/repo"
git -C "$TMPDIR/repo" commit --allow-empty -m "init"
git -C "$TMPDIR/repo" push -u origin main
git -C "$TMPDIR/repo" remote set-head origin main

# First entry in report mode installs hooks and local git config.
(
  cd "$TMPDIR/repo"
  export PRJ_ROOT="$TMPDIR/repo"
  # shellcheck source=/dev/null
  source "$REPORT_SHELL_HOOK"
  command -v git-worktree-manager >/dev/null
)

for h in reference-transaction post-checkout post-rewrite; do
  test -x "$TMPDIR/repo/.git/hooks/$h"
done
test "$(git -C "$TMPDIR/repo" config --local --get remote.origin.prune)" = "true"
test "$(git -C "$TMPDIR/repo" config --local --get worktreeManager.unattended)" = "report"

# Wait briefly for any detached backstop sweep to finish writing last-sweep.json.
wait_for_last_sweep

# Record mtimes of hooks and .git/config, then enter a second time.
mtime_rt=$(file_mtime "$TMPDIR/repo/.git/hooks/reference-transaction")
mtime_pc=$(file_mtime "$TMPDIR/repo/.git/hooks/post-checkout")
mtime_pr=$(file_mtime "$TMPDIR/repo/.git/hooks/post-rewrite")
mtime_cfg=$(file_mtime "$TMPDIR/repo/.git/config")

sleep 1
(
  cd "$TMPDIR/repo"
  export PRJ_ROOT="$TMPDIR/repo"
  # shellcheck source=/dev/null
  source "$REPORT_SHELL_HOOK"
)

test "$mtime_rt" = "$(file_mtime "$TMPDIR/repo/.git/hooks/reference-transaction")"
test "$mtime_pc" = "$(file_mtime "$TMPDIR/repo/.git/hooks/post-checkout")"
test "$mtime_pr" = "$(file_mtime "$TMPDIR/repo/.git/hooks/post-rewrite")"
test "$mtime_cfg" = "$(file_mtime "$TMPDIR/repo/.git/config")"

# With sweep.mode = "report", a fetch moving origin/main leaves a report and removes nothing.
git -C "$TMPDIR/repo" config --local worktreeManager.idle 0s
git -C "$TMPDIR/repo" worktree add -b landed "$TMPDIR/repo.worktrees/landed" origin/main
git clone "$TMPDIR/remote.git" "$TMPDIR/pusher"
git -C "$TMPDIR/pusher" commit --allow-empty -m "advance"
git -C "$TMPDIR/pusher" push origin main
rm -f "$XDG_STATE_HOME"/git-worktree-manager/*/last-sweep.json
git -C "$TMPDIR/repo" fetch origin
wait_for_last_sweep
test -d "$TMPDIR/repo.worktrees/landed"

# With sweep.mode = "apply", entering updates config to "sweep" and a fetch removes the landed worktree.
(
  cd "$TMPDIR/repo"
  export PRJ_ROOT="$TMPDIR/repo"
  # shellcheck source=/dev/null
  source "$APPLY_SHELL_HOOK"
)
test "$(git -C "$TMPDIR/repo" config --local --get worktreeManager.unattended)" = "sweep"
git -C "$TMPDIR/pusher" commit --allow-empty -m "advance 2"
git -C "$TMPDIR/pusher" push origin main
git -C "$TMPDIR/repo" fetch origin
for _ in $(seq 1 50); do
  if [ ! -d "$TMPDIR/repo.worktrees/landed" ]; then
    break
  fi
  sleep 0.1
done
test ! -d "$TMPDIR/repo.worktrees/landed"

# Shared build caches and automatic provisioning across two worktrees.
git -C "$TMPDIR/repo" worktree add -b wt-a "$TMPDIR/repo.worktrees/wt-a" origin/main
git -C "$TMPDIR/repo" worktree add -b wt-b "$TMPDIR/repo.worktrees/wt-b" origin/main

workdir="$TMPDIR"
(
  set +u
  cd "$workdir/repo.worktrees/wt-a"
  export PRJ_ROOT="$workdir/repo.worktrees/wt-a"
  # shellcheck source=/dev/null
  source "$CACHES_SHELL_HOOK"
  test -n "$WORKTREE_MANAGER_BUILD_ROOT"
  test -n "$WORKTREE_MANAGER_BUILD_DIR"
  test -n "$CARGO_BUILD_BUILD_DIR"
  test -n "$CARGO_TARGET_DIR"
  test -n "$PYTHONPYCACHEPREFIX"
  test -n "$UV_PROJECT_ENVIRONMENT"
  test -f "$WORKTREE_MANAGER_BUILD_ROOT/REPO"
  test -f "$WORKTREE_MANAGER_BUILD_DIR/WORKTREE"
  printf '%s\n' "$CARGO_BUILD_BUILD_DIR" >"$workdir/shared-a"
  printf '%s\n' "$CARGO_TARGET_DIR" >"$workdir/target-a"
)

(
  set +u
  cd "$workdir/repo.worktrees/wt-b"
  export PRJ_ROOT="$workdir/repo.worktrees/wt-b"
  # shellcheck source=/dev/null
  source "$CACHES_SHELL_HOOK"
  test -f "$WORKTREE_MANAGER_BUILD_DIR/WORKTREE"
  test "$CARGO_BUILD_BUILD_DIR" = "$(cat "$workdir/shared-a")"
  test "$CARGO_TARGET_DIR" != "$(cat "$workdir/target-a")"
)

# A variable already set before the dev shell loads keeps its value.
(
  set +u
  cd "$workdir/repo.worktrees/wt-a"
  export PRJ_ROOT="$workdir/repo.worktrees/wt-a"
  export CARGO_TARGET_DIR="/custom/target"
  # shellcheck source=/dev/null
  source "$CACHES_SHELL_HOOK"
  test "$CARGO_TARGET_DIR" = "/custom/target"
)

touch "$out"
