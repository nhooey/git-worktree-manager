{
  description = "Remove git worktrees and branches once their work lands, archive what would be lost, and keep worktrees' build output outside them and shared";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

    flake-parts = {
      url = "github:hercules-ci/flake-parts";
      inputs.nixpkgs-lib.follows = "nixpkgs";
    };

    systems.url = "github:nix-systems/default";

    # `agent-skills-nix` is the builder library, not a skill — it provides the
    # `flakeModules.devshellSkills` flake-parts module that wires the dev-shell
    # skill set in below. That module bundles numtide/devshell, so this flake
    # needs no `devshell` input of its own. The skill sources themselves are NOT
    # inputs here: they live only in the `skills-devshell/` sub-flake's lock,
    # which this dev shell invokes at RUNTIME (never as a root input), keeping
    # this flake a leaf with zero skill inputs.
    agent-skills-nix = {
      url = "github:nhooey/agent-skills-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    crane.url = "github:ipetkov/crane";

    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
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
        flakeModule = flake-parts.lib.importApply ./flake-module.nix { inherit withSystem; };
      in
      {
        systems = import systems;

        flake.flakeModules.default = flakeModule;

        imports = [
          inputs.agent-skills-nix.flakeModules.devshellSkills
          inputs.treefmt-nix.flakeModule
        ];

        # numtide/devshell installs its launcher as $DEVSHELL_DIR/bin/<name>,
        # so the name must not be a command's: inside this devshell it would
        # shadow the real command.
        agent-skills-nix.devshellSkills = {
          name = "git-worktree-manager-dev";
        };

        perSystem =
          {
            pkgs,
            lib,
            config,
            system,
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
            # builds its dependencies once for every check below. The source
            # uses lib.fileset so edits to docs like README.md trigger no Rust
            # rebuilds, while keeping JSON fixtures under src/ and all fixtures
            # under tests/fixtures/.
            craneLib = inputs.crane.mkLib pkgs;
            crate = craneLib.crateNameFromCargoToml { cargoToml = ./Cargo.toml; };
            src = lib.fileset.toSource {
              root = ./.;
              fileset = lib.fileset.unions [
                (craneLib.fileset.commonCargoSources ./.)
                (lib.fileset.fileFilter (file: file.hasExt "json") ./src)
                ./tests/fixtures
              ];
            };
            commonArgs = {
              inherit src;
              strictDeps = true;
            };
            cargoArtifacts = craneLib.buildDepsOnly commonArgs;
            withArtifacts = commonArgs // {
              inherit cargoArtifacts;
            };

            mkTestShell =
              worktreesCfg:
              (flake-parts.lib.mkFlake { inherit inputs; } {
                systems = [ system ];
                imports = [
                  inputs.agent-skills-nix.inputs.devshell.flakeModule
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
          in
          {
            packages = {
              # The binary, under the name in Cargo.toml. Its tests run in the
              # `crate-tests` check.
              ${crate.pname} = craneLib.buildPackage (
                withArtifacts
                // {
                  doCheck = false;
                  meta = {
                    description = "Remove git worktrees and branches once their work lands, and lose nothing";
                    license = lib.licenses.asl20;
                    mainProgram = crate.pname;
                  };
                }
              );
              default = config.packages.${crate.pname};

              # The Claude Code plugin `git-worktree-manager-hooks`: plugin/
              # with its scripts' jq and git as store paths. Exposes
              # `passthru.claudePluginName` and `passthru.version` for
              # agent-plugins-nixpkgs' `mkMarketplace`.
              hooks-plugin =
                let
                  manifest = lib.importJSON ./plugin/.claude-plugin/plugin.json;
                in
                pkgs.runCommand "claude-plugin-${manifest.name}-${manifest.version}"
                  {
                    passthru = {
                      claudePluginName = manifest.name;
                      inherit (manifest) version;
                    };
                  }
                  ''
                    cp -r ${./plugin} $out
                    chmod -R u+w $out
                    substituteInPlace $out/scripts/hook-lib.sh \
                      --replace-fail 'WT_JQ=jq' 'WT_JQ=${lib.getExe pkgs.jq}' \
                      --replace-fail 'WT_GIT=git' 'WT_GIT=${lib.getExe pkgs.git}'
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
                    nativeBuildInputs = [ pkgs.jq ];
                    passthru = {
                      antigravityPluginName = manifest.name;
                      inherit (manifest) version;
                    };
                  }
                  ''
                    mkdir -p "$out"
                    cp ${./plugins/antigravity/plugin.json} "$out/plugin.json"
                    cp ${hooksJson} "$out/hooks.json"
                    jq empty "$out/plugin.json"
                    jq empty "$out/hooks.json"
                  '';
            };

            checks = {
              package = config.packages.default;

              # The package runs: `git-worktree-manager --version` prints the
              # version in Cargo.toml.
              package-runs = pkgs.testers.testVersion {
                package = config.packages.default;
                inherit (crate) version;
              };

              # The tests that run git and ps do so in temporary repositories.
              crate-tests = craneLib.cargoNextest (
                withArtifacts
                // {
                  cargoNextestExtraArgs = "--no-fail-fast";
                  nativeCheckInputs = [ pkgs.fish ] ++ runtimeInputs;
                }
              );

              crate-clippy = craneLib.cargoClippy (
                withArtifacts
                // {
                  cargoClippyExtraArgs = "--all-targets -- --deny warnings";
                }
              );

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
                    PLUGIN_ROOT=${config.packages.hooks-plugin} bats ${./tests/plugin}/hooks.bats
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
                    DENY_FIXTURE=${./tests/fixtures/pre_tool_use/deny-non-file-tool.json} \
                      bats ${./tests/plugin}/antigravity.bats
                    touch "$out"
                  '';

              dev-shell-module =
                pkgs.runCommand "dev-shell-module-check"
                  {
                    nativeBuildInputs = runtimeInputs ++ [ pkgs.coreutils ];
                  }
                  ''
                    set -euo pipefail
                    export HOME="$TMPDIR/home"
                    export XDG_STATE_HOME="$TMPDIR/state"
                    export XDG_CACHE_HOME="$TMPDIR/cache"
                    export XDG_CONFIG_HOME="$TMPDIR/config"
                    mkdir -p "$HOME" "$XDG_STATE_HOME" "$XDG_CACHE_HOME" "$XDG_CONFIG_HOME"
                    export GIT_AUTHOR_NAME="Test"
                    export GIT_AUTHOR_EMAIL="test@example.com"
                    export GIT_COMMITTER_NAME="Test"
                    export GIT_COMMITTER_EMAIL="test@example.com"

                    git init --bare -b main "$TMPDIR/remote.git"
                    git clone "$TMPDIR/remote.git" "$TMPDIR/repo"
                    git -C "$TMPDIR/repo" commit --allow-empty -m "init"
                    git -C "$TMPDIR/repo" push -u origin main
                    git -C "$TMPDIR/repo" remote set-head origin main

                    # First entry in report mode installs hooks and local git config.
                    (
                      cd "$TMPDIR/repo"
                      export PRJ_ROOT="$TMPDIR/repo"
                      eval "${reportTestShell.shellHook}"
                      command -v git-worktree-manager >/dev/null
                    )

                    for h in reference-transaction post-checkout post-rewrite; do
                      test -x "$TMPDIR/repo/.git/hooks/$h"
                    done
                    test "$(git -C "$TMPDIR/repo" config --local --get remote.origin.prune)" = "true"
                    test "$(git -C "$TMPDIR/repo" config --local --get worktreeManager.unattended)" = "report"

                    # Wait briefly for any detached backstop sweep to finish writing last-sweep.json.
                    for _ in $(seq 1 50); do
                      if find "$XDG_STATE_HOME" -name last-sweep.json | grep -q .; then
                        break
                      fi
                      sleep 0.1
                    done

                    # Record mtimes of hooks and .git/config, then enter a second time.
                    mtime_rt=$(stat -c %Y "$TMPDIR/repo/.git/hooks/reference-transaction" 2>/dev/null || stat -f %m "$TMPDIR/repo/.git/hooks/reference-transaction")
                    mtime_pc=$(stat -c %Y "$TMPDIR/repo/.git/hooks/post-checkout" 2>/dev/null || stat -f %m "$TMPDIR/repo/.git/hooks/post-checkout")
                    mtime_pr=$(stat -c %Y "$TMPDIR/repo/.git/hooks/post-rewrite" 2>/dev/null || stat -f %m "$TMPDIR/repo/.git/hooks/post-rewrite")
                    mtime_cfg=$(stat -c %Y "$TMPDIR/repo/.git/config" 2>/dev/null || stat -f %m "$TMPDIR/repo/.git/config")

                    sleep 1
                    (
                      cd "$TMPDIR/repo"
                      export PRJ_ROOT="$TMPDIR/repo"
                      eval "${reportTestShell.shellHook}"
                    )

                    test "$mtime_rt" = "$(stat -c %Y "$TMPDIR/repo/.git/hooks/reference-transaction" 2>/dev/null || stat -f %m "$TMPDIR/repo/.git/hooks/reference-transaction")"
                    test "$mtime_pc" = "$(stat -c %Y "$TMPDIR/repo/.git/hooks/post-checkout" 2>/dev/null || stat -f %m "$TMPDIR/repo/.git/hooks/post-checkout")"
                    test "$mtime_pr" = "$(stat -c %Y "$TMPDIR/repo/.git/hooks/post-rewrite" 2>/dev/null || stat -f %m "$TMPDIR/repo/.git/hooks/post-rewrite")"
                    test "$mtime_cfg" = "$(stat -c %Y "$TMPDIR/repo/.git/config" 2>/dev/null || stat -f %m "$TMPDIR/repo/.git/config")"

                    # With sweep.mode = "report", a fetch moving origin/main leaves a report and removes nothing.
                    git -C "$TMPDIR/repo" config --local worktreeManager.idle 0s
                    git -C "$TMPDIR/repo" worktree add -b landed "$TMPDIR/repo.worktrees/landed" origin/main
                    git clone "$TMPDIR/remote.git" "$TMPDIR/pusher"
                    git -C "$TMPDIR/pusher" commit --allow-empty -m "advance"
                    git -C "$TMPDIR/pusher" push origin main
                    rm -f "$XDG_STATE_HOME"/git-worktree-manager/*/last-sweep.json
                    git -C "$TMPDIR/repo" fetch origin
                    for _ in $(seq 1 50); do
                      if find "$XDG_STATE_HOME" -name last-sweep.json | grep -q .; then
                        break
                      fi
                      sleep 0.1
                    done
                    test -d "$TMPDIR/repo.worktrees/landed"

                    # With sweep.mode = "apply", entering updates config to "sweep" and a fetch removes the landed worktree.
                    (
                      cd "$TMPDIR/repo"
                      export PRJ_ROOT="$TMPDIR/repo"
                      eval "${applyTestShell.shellHook}"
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
                      eval "${cachesTestShell.shellHook}"
                      test -n "$WORKTREE_MANAGER_BUILD_ROOT"
                      test -n "$WORKTREE_MANAGER_BUILD_DIR"
                      test -n "$CARGO_BUILD_BUILD_DIR"
                      test -n "$CARGO_TARGET_DIR"
                      test -n "$PYTHONPYCACHEPREFIX"
                      test -n "$UV_PROJECT_ENVIRONMENT"
                      test -f "$WORKTREE_MANAGER_BUILD_ROOT/REPO"
                      test -f "$WORKTREE_MANAGER_BUILD_DIR/WORKTREE"
                      printf '%s\n' "$CARGO_BUILD_BUILD_DIR" > "$workdir/shared-a"
                      printf '%s\n' "$CARGO_TARGET_DIR" > "$workdir/target-a"
                    )

                    (
                      set +u
                      cd "$workdir/repo.worktrees/wt-b"
                      export PRJ_ROOT="$workdir/repo.worktrees/wt-b"
                      eval "${cachesTestShell.shellHook}"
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
                      eval "${cachesTestShell.shellHook}"
                      test "$CARGO_TARGET_DIR" = "/custom/target"
                    )

                    touch "$out"
                  '';
            };

            treefmt = {
              projectRootFile = "flake.nix";
              programs = {
                nixfmt.enable = true;
                rustfmt.enable = true;
              };
            };

            # fish runs the `env --shell fish` test, which cargo test skips
            # without it.
            devshells.default = {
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
    );
}
