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

        # The built plugin's hook scripts: shellcheck, then
        # tests/plugin/hooks.bats with a stub `git-worktree-manager`
        # over temporary repositories.
        hooks-plugin =
          pkgs.runCommand "git-worktree-manager-hooks-plugin-check"
            {
              nativeBuildInputs = [
                pkgs.bash
                pkgs.bats
                pkgs.git
                pkgs.jq
                pkgs.shellcheck
              ];
            }
            ''
              shellcheck -x -P SCRIPTDIR ${config.packages.hooks-plugin}/scripts/*.sh
              export TMPDIR=$PWD/tmp
              mkdir -p "$TMPDIR"
              PLUGIN_ROOT=${config.packages.hooks-plugin} bats ${../tests/plugin}/hooks.bats
              touch $out
            '';

        # The built Antigravity plugin: tests/plugin/antigravity.bats
        # validates the manifest, resolved store path, symlink-free
        # layout, and a smoke invocation of the wired command.
        antigravity-plugin =
          pkgs.runCommand "git-worktree-manager-antigravity-plugin-check"
            {
              nativeBuildInputs = [
                pkgs.bash
                pkgs.bats
                pkgs.jq
              ];
            }
            ''
              PLUGIN_ROOT=${config.packages.antigravity-plugin} \
              EXPECTED_BIN=${lib.getExe config.packages.${crate.pname}} \
              EXPECTED_VERSION=${lib.escapeShellArg crate.version} \
              DENY_FIXTURE=${../tests/fixtures/pre_tool_use/deny-non-file-tool.json} \
                bats ${../tests/plugin}/antigravity.bats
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

      # `checks.hooks-plugin` runs `shellcheck -x -P SCRIPTDIR` over the sourced
      # plugin scripts; treefmt's bare shellcheck cannot follow SCRIPTDIR sources.
      treefmt.programs.shellcheck.enable = false;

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
