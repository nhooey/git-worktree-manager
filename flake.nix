{
  description = "Remove git worktrees and branches once their work lands, archive what would be lost, and keep worktrees' build output outside them and shared";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };

    systems.url = "github:nix-systems/default";

    cli-plugins = {
      url = "github:nhooey/cli-plugins";
      inputs = {
        flake-parts.follows = "flake-parts";
        nixpkgs.follows = "nixpkgs";
        systems.follows = "systems";
      };
    };

    crane.url = "github:ipetkov/crane";
  };

  outputs =
    inputs@{
      flake-parts,
      systems,
      ...
    }:
    flake-parts.lib.mkFlake { inherit inputs; } (
      { withSystem, ... }:
      let
        flakeModule = flake-parts.lib.importApply ./nix/flake-module.nix { inherit withSystem; };
      in
      {
        systems = import systems;

        flake.flakeModules.default = flakeModule;

        # Partition development-only outputs (`checks`, `devShells`, `formatter`)
        # into `./dev`, keeping `devshell` and `treefmt-nix` out of the root
        # `flake.lock` for downstream consumers.
        imports = [
          inputs.flake-parts.flakeModules.partitions
        ];

        partitionedAttrs = {
          checks = "dev";
          devShells = "dev";
          formatter = "dev";
        };

        partitions.dev = {
          extraInputsFlake = ./dev;
          module = {
            imports = [ ./dev/flake-module.nix ];
          };
        };

        perSystem =
          {
            pkgs,
            lib,
            config,
            ...
          }:
          let
            # What the binary runs: git, and ps (adv_cmds on macOS, procps
            # elsewhere; a Nix builder can't run macOS's setuid /bin/ps). The
            # package isn't wrapped: the hook's shim starts it once per
            # committed transaction, and a wrapper would add one more process
            # start to each. It finds both on the PATH.
            runtimeInputs = [
              pkgs.git
              pkgs.ps
            ];

            # The crate. crane reads its name and version from Cargo.toml, and
            # cli-plugins's mkCraneChecks shares dev-profile deps across clippy
            # and nextest while building the release package with doCheck = false.
            # extraFilesets keeps shipped defaults under config/, plugin
            # manifests and hook definitions under plugins/, JSON fixtures
            # under src/, and all fixtures under tests/fixtures/ in the
            # filtered source.
            craneLib = inputs.crane.mkLib pkgs;
            crate = craneLib.crateNameFromCargoToml { cargoToml = ./Cargo.toml; };
            craneChecks = inputs.cli-plugins.lib.mkCraneChecks {
              inherit pkgs lib craneLib;
              root = ./.;
              extraFilesets = [
                ./config
                ./plugins
                (lib.fileset.fileFilter (file: file.hasExt "json") ./src)
                ./tests/fixtures
              ];
              nextestArgs = "--no-fail-fast";
              extraPackageArgs = {
                meta = {
                  description = "Remove git worktrees and branches once their work lands, and lose nothing";
                  license = lib.licenses.asl20;
                  mainProgram = crate.pname;
                };
              };
              extraNextestArgs = {
                nativeCheckInputs = [ pkgs.fish ] ++ runtimeInputs;
              };
            };
          in
          {
            _module.args.cargoWorkspace = {
              inherit crate craneChecks runtimeInputs;
            };

            packages = {
              # The binary, under the name in Cargo.toml. Its tests run in the
              # `crate-tests` check.
              ${crate.pname} = craneChecks.package;
              default = config.packages.${crate.pname};

              # The Claude Code plugin `git-worktree-manager-hooks`: plugins/claude/
              # with its hooks wired directly to the package's store path. Exposes
              # `passthru.claudePluginName` and `passthru.version` for
              # agent-plugins-nixpkgs' `mkMarketplace`.
              hooks-plugin =
                let
                  manifest = lib.importJSON ./plugins/claude/.claude-plugin/plugin.json;
                  hooksJson = pkgs.replaceVars ./plugins/claude/hooks/hooks.json {
                    gitWorktreeManager = config.packages.${crate.pname};
                  };
                in
                pkgs.runCommand "claude-plugin-${manifest.name}-${manifest.version}"
                  {
                    passthru = {
                      claudePluginName = manifest.name;
                      inherit (manifest) version;
                    };
                  }
                  ''
                    mkdir -p "$out/.claude-plugin" "$out/hooks"
                    cp ${./plugins/claude/.claude-plugin/plugin.json} "$out/.claude-plugin/plugin.json"
                    cp ${hooksJson} "$out/hooks/hooks.json"
                  '';

              # The Antigravity plugin `git-worktree-manager`: plugins/antigravity/
              # with its PreToolUse hook wired to the package's store path. Exposes
              # `passthru.antigravityPluginName` and `passthru.version` for
              # agent-plugins-nix's `mkAntigravityPluginDir`.
              antigravity-plugin =
                let
                  manifest = lib.importJSON ./plugins/antigravity/plugin.json;
                  hooksJson = pkgs.replaceVars ./plugins/antigravity/hooks.json {
                    gitWorktreeManager = config.packages.${crate.pname};
                  };
                in
                pkgs.runCommand "antigravity-plugin-${manifest.name}-${manifest.version}"
                  {
                    passthru = {
                      antigravityPluginName = manifest.name;
                      inherit (manifest) version;
                    };
                  }
                  ''
                    mkdir -p "$out"
                    cp ${./plugins/antigravity/plugin.json} "$out/plugin.json"
                    cp ${hooksJson} "$out/hooks.json"
                  '';
            };
          };
      }
    );
}
