# Drive's packages for Nix: the agent (`drive-agent`) and the node
# (`drive-node`), built with crane on the same pins as devenv.yaml (nixpkgs,
# rust-overlay) and the same Rust as rust-toolchain.toml (1.99.1).
#
#   nix build .#drive           # the agent: Linux with the FUSE mount, macOS without
#   nix build .#drive-node
#
# The program is becoming `drive` (`drive serve`, `drive mount`, …), with
# `drive-agent` kept as an alias. Until the crate is renamed the package
# installs bin/drive-agent plus bin/drive pointing at it, so services can
# call bin/drive now and keep working after the rename. `drive-agent` is an
# alias attribute of `drive`.
#
# Development stays in devenv (devenv.nix); this flake only packages.
#
# The web app (apps/drive) is not part of these builds: it depends on
# app-shell, a private repository, which a builder without GitHub
# credentials cannot fetch. The build source leaves apps/ out and the
# dependencies are vendored from a lockfile without app-shell's entry, so
# nothing private is ever fetched; cargo drops the entries only the app used
# (the build runs offline, without --locked).
{
  description = "Drive: the agent and the node, and modules that keep them on the latest release";

  inputs = {
    # The pins in devenv.yaml.
    nixpkgs.url = "github:NixOS/nixpkgs/8ce4ef6cb6f871616146b9fe26d2a5ae594e94fe";
    rust-overlay = {
      url = "github:oxalica/rust-overlay/5b9f1198b59bcb31c5c3250b332e7d77590e6306";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # Nixpkgs 26.11 dropped x86_64-darwin (the Mac Pro); 26.05 is its last
    # release. A consumer with its own 26.05 darwin pin makes this follow it.
    nixpkgs-x86_64-darwin.url = "github:NixOS/nixpkgs/36fd15bbb657815e2028e31d715c2e43a1230c91";
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      self,
      nixpkgs,
      nixpkgs-x86_64-darwin,
      rust-overlay,
      crane,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-darwin"
        "x86_64-darwin"
      ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f system);

      perSystem =
        system:
        let
          pkgs = import (if system == "x86_64-darwin" then nixpkgs-x86_64-darwin else nixpkgs) {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          inherit (pkgs) lib;
          isLinux = pkgs.stdenv.hostPlatform.isLinux;

          toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          craneLib = (crane.mkLib pkgs).overrideToolchain (_: toolchain);

          # The lockfile without the web app's private dependency, for
          # vendoring only: Cargo.lock itself stays as it is, and cargo drops
          # the entries only the web app used (offline, every source
          # vendored, no --locked).
          lock = lib.importTOML ./Cargo.lock;
          privateSources = [ "git+https://github.com/FastTrackStudios/app-shell" ];
          isPrivate = p: p ? source && lib.any (s: lib.hasPrefix s p.source) privateSources;
          prunedLock = lock // {
            package = lib.filter (p: !(isPrivate p) && p.name != "drive-app") lock.package;
          };

          # Rust sources plus the assets drive-sites embeds; no apps/ (the
          # build drops it from the workspace's members), no target/. A plain path, not a derivation, so evaluating the
          # package for another platform (the Mac Pro, from Linux) needs no
          # build (no import-from-derivation).
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.unions [
              ./Cargo.toml
              ./Cargo.lock
              ./rust-toolchain.toml
              ./crates
              ./assets
            ];
          };

          # The FUSE mount is Linux's; on macOS the agent builds without it
          # (`serve` needs none of it).
          agentFeatures = if isLinux then "" else "--no-default-features";

          common = {
            inherit src;
            pname = "drive";
            version = (lib.importTOML ./Cargo.toml).workspace.package.version or "0.1.0";
            strictDeps = true;
            cargoVendorDir = craneLib.vendorCargoDeps {
              cargoLockParsed = prunedLock;
              # pdfcraft's repository commits Cargo.toml.orig files, a name
              # `cargo package` (which crane vendors git crates with)
              # refuses, and its crates include_bytes! fonts from the
              # repository's assets/, outside the crate, which a vendored
              # crate does not have: copy those into the crate.
              overrideVendorGitCheckout =
                _: drv:
                drv.overrideAttrs (old: {
                  nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [ pkgs.python3 ];
                  postPatch = ''
                    find . -name Cargo.toml.orig -delete
                    python3 ${./nix/inline-repo-includes.py}
                  '';
                });
            };
            # The lockfile loses entries only the web app used: let cargo
            # prune them, offline (every source is vendored).
            cargoExtraArgs = "--offline";
            # The workspace without the web app (left out of src).
            postPatch = ''
              sed -i -e 's#,[[:space:]]*"apps/\*"##' -e 's#"apps/\*",\{0,1\}##' Cargo.toml
              if grep -q '"apps/\*"' Cargo.toml; then
                echo "flake.nix: could not drop apps/* from the workspace members" >&2
                exit 1
              fi
            '';
            nativeBuildInputs = [
              pkgs.pkg-config
              pkgs.cmake
              pkgs.perl
            ];
            buildInputs = lib.optionals isLinux [ pkgs.fuse3 ];
            doCheck = false;
          };

          # One dependency build for both binaries.
          cargoArtifacts = craneLib.buildDepsOnly (
            common
            // {
              cargoExtraArgs = "--offline -p drive-agent -p drive-node ${agentFeatures}";
            }
          );

          bin =
            name: extra: extra':
            craneLib.buildPackage (
              common
              // {
                inherit cargoArtifacts;
                pname = name;
                cargoExtraArgs = "--offline -p ${name} ${extra}";
                meta.mainProgram = name;
              }
              // extra'
            );
        in
        {
          # bin/drive, whatever the binary is called (the rename makes it
          # bin/drive itself; then bin/drive-agent is the alias).
          drive = bin "drive-agent" agentFeatures {
            postInstall = ''
              if [ ! -e $out/bin/drive ]; then ln -s drive-agent $out/bin/drive; fi
              if [ ! -e $out/bin/drive-agent ]; then ln -s drive $out/bin/drive-agent; fi
            '';
            meta.mainProgram = "drive";
          };
          drive-node = bin "drive-node" "" { };
          # dx matching the dioxus crate: builds the desktop app.
          dx = pkgs.callPackage ./nix/dx.nix { };
        }
        // lib.optionalAttrs isLinux {
          # The desktop app (apps/drive, feature `desktop`): Drive in the
          # system tray, its window a click away. dx makes it (`dx bundle
          # --package-types deb`): the binary with its asset!() table filled
          # in (a plain cargo build leaves placeholders), its assets, the
          # launcher entry and the icons; the package is that .deb unpacked.
          # Its own source and lockfile (the whole workspace, app-shell
          # included: public since 2026-11-24), so the agent's and the
          # node's store paths do not move with it. macOS gets Drive.app
          # from the release (macos/bundle-app.sh: dx bundle plus the File
          # Provider extension).
          drive-desktop =
            let
              desktopSrc = lib.fileset.toSource {
                root = ./.;
                fileset = lib.fileset.unions [
                  ./Cargo.toml
                  ./Cargo.lock
                  ./rust-toolchain.toml
                  ./crates
                  ./assets
                  ./apps/drive
                ];
              };
              runtimeLibs = [
                pkgs.wayland
                pkgs.libxkbcommon
                pkgs.vulkan-loader
                pkgs.libGL
                pkgs.fontconfig
                pkgs.freetype
              ];
              args = {
                src = desktopSrc;
                pname = "drive-desktop";
                version = common.version;
                strictDeps = true;
                cargoVendorDir = craneLib.vendorCargoDeps {
                  cargoLock = ./Cargo.lock;
                  overrideVendorGitCheckout =
                    _: drv:
                    drv.overrideAttrs (old: {
                      nativeBuildInputs = (old.nativeBuildInputs or [ ]) ++ [ pkgs.python3 ];
                      postPatch = ''
                        find . -name Cargo.toml.orig -delete
                        python3 ${./nix/inline-repo-includes.py}
                      '';
                    });
                };
                cargoExtraArgs = "--locked -p drive-app --no-default-features --features desktop";
                nativeBuildInputs = [
                  pkgs.pkg-config
                  pkgs.cmake
                  pkgs.perl
                  pkgs.makeWrapper
                  pkgs.wrapGAppsHook3
                  # stylo's build script (Blitz's style engine).
                  pkgs.python3
                ];
                buildInputs = [
                  pkgs.gtk3
                  pkgs.webkitgtk_4_1
                  pkgs.libsoup_3
                  pkgs.glib
                  pkgs.openssl
                  pkgs.fuse3
                ]
                ++ runtimeLibs;
                doCheck = false;
              };
              dx = pkgs.callPackage ./nix/dx.nix { };
            in
            craneLib.mkCargoDerivation (
              args
              // {
                cargoArtifacts = craneLib.buildDepsOnly args;
                # The package is the app, not the build's target/.
                doInstallCargoArtifacts = false;
                nativeBuildInputs = args.nativeBuildInputs ++ [
                  dx
                  pkgs.dpkg
                  # What buildPackage does after its install: no store paths
                  # of the vendored sources or the toolchain in the binary
                  # (they would be its runtime closure, about 4 GB).
                  craneLib.removeReferencesToVendoredSourcesHook
                  craneLib.removeReferencesToRustToolchainHook
                ];
                dontWrapGApps = true;
                # dx keeps its own state under HOME.
                buildPhaseCargoCommand = ''
                  export HOME=$(mktemp -d)
                  (cd apps/drive && dx bundle --release --locked --platform linux --renderer native \
                    --no-default-features --features desktop --package-types deb --out-dir "$PWD/../../deb")
                '';
                installPhaseCommand = ''
                  dpkg-deb -x deb/*.deb unpacked
                  mkdir -p $out
                  cp -r unpacked/usr/. $out/
                '';
                # GTK's and the GPU's libraries; gappsWrapperArgs is filled
                # in at fixup, so wrap after it.
                postFixup = ''
                  wrapProgram $out/bin/drive-app \
                    "''${gappsWrapperArgs[@]}" \
                    --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath runtimeLibs}
                '';
                meta.mainProgram = "drive-app";
              }
            );
        };
    in
    {
      packages = forAll (
        system:
        let
          p = perSystem system;
        in
        p
        // {
          drive-agent = p.drive;
          default = p.drive;
        }
      );

      # services.drive: Drive installed and kept on the latest release
      # (drive-update), configured through Nix (docs/nix.md).
      homeManagerModules.default = import ./nix/hm-module.nix self;
      darwinModules.default = import ./nix/darwin-module.nix self;

      checks = forAll (
        system:
        let
          pkgs =
            (if system == "x86_64-darwin" then nixpkgs-x86_64-darwin else nixpkgs).legacyPackages.${system};
        in
        {
          # drive-update's logic against a fake GitHub, Nix and systemctl,
          # and shellcheck.
          drive-update =
            pkgs.runCommand "drive-update-test"
              {
                nativeBuildInputs = [
                  pkgs.bash
                  pkgs.coreutils
                  pkgs.curl
                  pkgs.jq
                  pkgs.gnused
                  pkgs.gnugrep
                  pkgs.gawk
                  pkgs.findutils
                  pkgs.gnutar
                  pkgs.gzip
                  pkgs.shellcheck
                ];
              }
              ''
                shellcheck -x ${./nix/drive-update.sh} ${./nix/tests/drive-update-test.sh}
                bash ${./nix/tests/drive-update-test.sh} ${./nix/drive-update.sh}
                touch $out
              '';
        }
        // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") {
          # The modules evaluated for Linux and macOS (home-manager and
          # nix-darwin stubbed), against today's setups.
          modules = import ./nix/tests/modules.nix {
            inherit self pkgs;
            inherit (nixpkgs) lib;
            darwinPkgs = nixpkgs.legacyPackages.aarch64-darwin;
          };
        }
      );
    };
}
