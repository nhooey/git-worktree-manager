# flakeModules.default: wires git-worktree-manager into a numtide devshell.
#
# Entering the devshell installs the three git hooks, sets the repository-local
# git config keys only when they differ, starts a detached backstop sweep when
# last-sweep.json is missing or older than an hour, and prints one line when
# items wait on a person.
#
# Called through `importApply` by flake.nix so the default package is this
# flake's own `git-worktree-manager`.
{ withSystem }:
{ lib, flake-parts-lib, ... }:
let
  inherit (lib)
    mkEnableOption
    mkIf
    mkOption
    types
    ;
in
{
  options.perSystem = flake-parts-lib.mkPerSystemOption (
    { system, ... }:
    {
      options.worktrees = {
        enable = (mkEnableOption "git-worktree-manager devshell integration") // {
          default = true;
        };

        sweep.mode = mkOption {
          type = types.enum [
            "report"
            "apply"
            "sweep"
          ];
          default = "report";
          description = ''
            Unattended sweep mode written to repository-local git config
            `worktreeManager.unattended`. `"apply"` maps to `"sweep"`.
          '';
        };

        package = mkOption {
          type = types.package;
          default = withSystem system ({ config, ... }: config.packages.default);
          defaultText = lib.literalMD "git-worktree-manager's `packages.<system>.default`";
          description = "The `git-worktree-manager` package offered in the dev shell.";
        };

        devshell = mkOption {
          type = types.str;
          default = "default";
          description = "The name, under `devshells`, of the dev shell to configure.";
        };
      };
    }
  );

  config.perSystem =
    { config, ... }:
    let
      cfg = config.worktrees;
      exe = lib.getExe cfg.package;
      unattendedMode = if cfg.sweep.mode == "apply" then "sweep" else cfg.sweep.mode;
    in
    {
      devshells.${cfg.devshell} = mkIf cfg.enable {
        commands = [
          {
            category = "worktrees";
            name = "git-worktree-manager";
            help = "Manage git worktrees, hooks, sweeps and shared build caches";
            package = cfg.package;
          }
        ];

        devshell.startup.worktrees-lifecycle = lib.noDepEntry ''
          __wt_root="''${PRJ_ROOT:-$PWD}"
          if git -C "$__wt_root" rev-parse --git-dir >/dev/null 2>&1; then
            ${exe} hook install --repository "$__wt_root" >/dev/null || true
            if [ "$(git -C "$__wt_root" config --local --get remote.origin.prune 2>/dev/null || true)" != "true" ]; then
              git -C "$__wt_root" config --local remote.origin.prune true
            fi
            if [ "$(git -C "$__wt_root" config --local --get worktreeManager.unattended 2>/dev/null || true)" != "${unattendedMode}" ]; then
              git -C "$__wt_root" config --local worktreeManager.unattended "${unattendedMode}"
            fi
            ${exe} sweep --backstop --repository "$__wt_root" || true
          fi
          unset __wt_root
        '';
      };
    };
}
