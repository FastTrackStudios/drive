# Drive's dev environment: devenv-fleet's Rust module (the 1.99.1 pin, mold,
# kache as the wrapper) is all the workspace needs; dx 0.8 for the web apps
# is nix/dx.nix (the lockfile's dioxus version), with the lockfile's
# wasm-bindgen-cli (below) and binaryen (the wasm-opt dx runs, Dioxus.toml's
# web.wasm_opt); brotli packs the web
# bundle (scripts/web-bundle.sh). ffmpeg makes video
# thumbnails (the sidecars' video producer); without it videos get none.
# fontconfig and freetype: the native app's text (Blitz), as in Studio.
# gh, jq and python3: scripts/release.sh, here and on the release runners.
# GTK 3, WebKitGTK 4.1 and libsoup 3 (Linux): the desktop app's tray and its
# web-view windows (app-shell's tray feature: ksni, gtk, wry).
{ pkgs, lib, inputs, ... }:
let
  pkgsDx = import inputs.nixpkgs-dx { inherit (pkgs.stdenv) system; };
  # wasm-bindgen-cli at Cargo.lock's wasm-bindgen (dx refuses any other), as
  # devenv-fleet's pkgs/wasm-bindgen-cli.nix builds it (pkgsDx's fetchers).
  wasmBindgen = pkgsDx.rustPlatform.buildRustPackage rec {
    pname = "wasm-bindgen-cli";
    version = "0.2.130";
    src = pkgsDx.fetchCrate {
      inherit pname version;
      hash = "sha256-9Og1O/6/VC3sc5hBjoIWBErmLW2UHGMsTQO+6+m/dng=";
    };
    cargoHash = "sha256-j81sUf1m5yXU4FJfGj7GV+hdqVCV8mRmNb0QIsMCjqw=";
    nativeBuildInputs = [ pkgsDx.pkg-config ];
    buildInputs = lib.optionals pkgsDx.stdenv.isLinux [ pkgsDx.openssl ];
    doCheck = false;
  };
in
{
  packages = [ pkgs.pkg-config pkgs.fuse3 pkgs.openssl pkgs.ffmpeg-headless pkgs.fontconfig pkgs.freetype pkgs.gh pkgs.jq pkgs.python3 pkgs.brotli (pkgs.callPackage ./nix/dx.nix { }) wasmBindgen pkgsDx.binaryen ]
    ++ lib.optionals pkgs.stdenv.isLinux [ pkgs.gtk3 pkgs.webkitgtk_4_1 pkgs.libsoup_3 pkgs.glib ];
}
