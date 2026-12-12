# Drive's dev environment: devenv-fleet's Rust module (the 1.99.1 pin, mold,
# kache as the wrapper) is all the workspace needs; dx 0.8 for the web apps
# is nix/dx.nix (the lockfile's dioxus version); brotli packs the web
# bundle (scripts/web-bundle.sh). ffmpeg makes video
# thumbnails (the sidecars' video producer); without it videos get none.
# fontconfig and freetype: the native app's text (Blitz), as in Studio.
# gh, jq and python3: scripts/release.sh, here and on the release runners.
# GTK 3, WebKitGTK 4.1 and libsoup 3 (Linux): the desktop app's tray and its
# web-view windows (app-shell's tray feature: ksni, gtk, wry).
{ pkgs, lib, ... }:
{
  packages = [ pkgs.pkg-config pkgs.fuse3 pkgs.openssl pkgs.ffmpeg-headless pkgs.fontconfig pkgs.freetype pkgs.gh pkgs.jq pkgs.python3 pkgs.brotli (pkgs.callPackage ./nix/dx.nix { }) ]
    ++ lib.optionals pkgs.stdenv.isLinux [ pkgs.gtk3 pkgs.webkitgtk_4_1 pkgs.libsoup_3 pkgs.glib ];
}
