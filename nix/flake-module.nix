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

        languages = mkOption {
          type = types.nullOr (types.listOf types.str);
          default = [ ];
          example = [
            "rust"
            "python"
          ];
          description = ''
            Languages whose shared build-cache variables `git-worktree-manager env`
            exports on dev shell entry. `null` auto-detects languages from the
            worktree root; `[ ]` exports only `WORKTREE_MANAGER_BUILD_ROOT` and
            `WORKTREE_MANAGER_BUILD_DIR`.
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
      languagesFlag = lib.optionalString (cfg.languages != null) (
        " --languages " + lib.escapeShellArg (lib.concatStringsSep "," cfg.languages)
      );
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
            if __wt_env=$(${exe} env${languagesFlag} --repository "$__wt_root"); then
              eval "$__wt_env"
            fi
            unset __wt_env
            ${exe} provision "$__wt_root" >/dev/null || true
            ${exe} sweep --backstop --repository "$__wt_root" || true
          fi
          unset __wt_root
        '';
      };
    };
}
