{
  inputs,
  config,
  ...
}:
let
  flakeModule = config.flake.flakeModules.default;
in
{
  imports = [
    inputs.devshell.flakeModule
    inputs.treefmt-nix.flakeModule
    inputs.nix-dev-modules.flakeModules.default
  ];

  perSystem =
    {
      pkgs,
      lib,
      config,
      system,
      cargoWorkspace,
      ...
    }:
    let
      inherit (cargoWorkspace) crate craneChecks runtimeInputs;

      mkTestShell =
        worktreesCfg:
        (inputs.flake-parts.lib.mkFlake { inherit inputs; } {
          systems = [ system ];
          imports = [
            inputs.devshell.flakeModule
            flakeModule
          ];
          perSystem = _: {
            worktrees = worktreesCfg // {
              package = config.packages.default;
            };
          };
        }).devShells.${system}.default;

      reportTestShell = mkTestShell {
        sweep.mode = "report";
      };
      applyTestShell = mkTestShell {
        sweep.mode = "apply";
      };
      cachesTestShell = mkTestShell {
        sweep.mode = "report";
        languages = [
          "rust"
          "python"
        ];
      };

      devShellModuleCheckSrc = lib.fileset.toSource {
        root = ../tests/checks;
        fileset = ../tests/checks/dev-shell-module-check.sh;
      };
    in
    {
      checks = {
        package = config.packages.default;

        # The package runs: `git-worktree-manager --version` prints the
        # version in Cargo.toml.
        package-runs = pkgs.testers.testVersion {
          package = config.packages.default;
          inherit (crate) version;
        };

        # The tests that run git and ps do so in temporary repositories.
        crate-tests = craneChecks.nextest;

        crate-clippy = craneChecks.clippy;

        # The built Claude Code plugin: verifies layout, zero symlinks,
        # substituted store path, absence of jq in its runtime closure,
        # and smoke invocations of both wired Rust hook subcommands.
        hooks-plugin =
          let
            closure = pkgs.closureInfo { rootPaths = [ config.packages.hooks-plugin ]; };
          in
          pkgs.runCommand "git-worktree-manager-hooks-plugin-check"
            {
              nativeBuildInputs = [
                pkgs.coreutils
                pkgs.findutils
                pkgs.gnugrep
              ];
            }
            ''
              plugin=${config.packages.hooks-plugin}
              expected_bin=${lib.getExe config.packages.${crate.pname}}
              test -z "$(find "$plugin" -type l)"
              test -f "$plugin/.claude-plugin/plugin.json"
              test -f "$plugin/hooks/hooks.json"
              test ! -e "$plugin/scripts"
              ! grep -q '@gitWorktreeManager@' "$plugin/hooks/hooks.json"
              grep -qF "$expected_bin hook session-start" "$plugin/hooks/hooks.json"
              grep -qF "$expected_bin hook subagent-stop" "$plugin/hooks/hooks.json"
              ! grep -qE '/[a-z0-9]{32}-jq(-|$)' ${closure}/store-paths
              out_start=$("$expected_bin" hook session-start </dev/null)
              test -z "$out_start"
              out_stop=$("$expected_bin" hook subagent-stop </dev/null)
              test -z "$out_stop"
              touch "$out"
            '';

        # The built Antigravity plugin: verifies layout, zero symlinks,
        # substituted store path, and a smoke invocation of the wired
        # PreToolUse Rust hook subcommand.
        antigravity-plugin =
          pkgs.runCommand "git-worktree-manager-antigravity-plugin-check"
            {
              nativeBuildInputs = [
                pkgs.coreutils
                pkgs.findutils
                pkgs.gnugrep
              ];
            }
            ''
              plugin=${config.packages.antigravity-plugin}
              expected_bin=${lib.getExe config.packages.${crate.pname}}
              test -z "$(find "$plugin" -type l)"
              test -f "$plugin/plugin.json"
              test -f "$plugin/hooks.json"
              ! grep -q '@gitWorktreeManager@' "$plugin/hooks.json"
              grep -qF "$expected_bin hook pre-tool-use" "$plugin/hooks.json"
              out_pre=$("$expected_bin" hook pre-tool-use < ${../tests/fixtures/pre_tool_use/deny-non-file-tool.json})
              test -z "$out_pre"
              touch "$out"
            '';

        dev-shell-module =
          pkgs.runCommand "dev-shell-module-check"
            {
              nativeBuildInputs = runtimeInputs ++ [
                pkgs.bash
                pkgs.coreutils
              ];
              env = {
                REPORT_SHELL_HOOK = "${pkgs.writeText "report-shell-hook.sh" reportTestShell.shellHook}";
                APPLY_SHELL_HOOK = "${pkgs.writeText "apply-shell-hook.sh" applyTestShell.shellHook}";
                CACHES_SHELL_HOOK = "${pkgs.writeText "caches-shell-hook.sh" cachesTestShell.shellHook}";
              };
            }
            ''
              bash ${devShellModuleCheckSrc}/dev-shell-module-check.sh
            '';
      };

      nixDevModules = {
        analysisShell = {
          enable = true;
          name = "git-worktree-manager-analysis";
          languages = [ "rust" ];
          extraPackages = [
            pkgs.cargo
            pkgs.rustc
          ];
        };

        treefmtPresets = {
          enable = true;
          markdown = false;
          rust = true;
        };
      };

      # numtide/devshell installs its launcher as $DEVSHELL_DIR/bin/<name>,
      # so the name must not be a command's: inside this devshell it would
      # shadow the real command.
      # fish runs the `env --shell fish` test, which cargo test skips
      # without it.
      devshells.default = {
        name = "git-worktree-manager-dev";
        packages = [
          pkgs.cargo
          pkgs.cargo-nextest
          pkgs.clippy
          pkgs.fish
          pkgs.rustc
          pkgs.rustfmt
        ]
        ++ runtimeInputs;
      };
    };
}
