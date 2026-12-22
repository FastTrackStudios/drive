#!/usr/bin/env bash
# Drive's web app, as a node serves it at `/` (`--app /=DIR`, or
# `drive serve --server-app /=DIR`): `dx bundle --platform web --release`
# of apps/drive, packed for the release.
#
#   bash scripts/web-bundle.sh [OUT]     (default ./dist)
#
#   OUT/drive-web-<version>.tar.gz   index.html at the top, the hashed files
#                                    under assets/ (the .wasm among them), a
#                                    .br and a .gz beside every file (the node
#                                    sends those as they are: ServeDir's
#                                    precompressed_br/gzip).
#
# dx is the lockfile's dioxus version (nix/dx.nix, in the dev shell): only
# that version can write the asset!() table into the build. SHA256SUMS is
# not written here: the release's publish job makes it over every tarball.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
out="${1:-dist}"
mkdir -p "$out"
out="$(cd "$out" && pwd)"

for tool in dx wasm-bindgen wasm-opt brotli gzip; do
    command -v "$tool" >/dev/null || { echo "web-bundle: no $tool on PATH (devenv.nix)" >&2; exit 1; }
done
locked="$(grep -A1 '^name = "dioxus"$' Cargo.lock | sed -n 's/^version = "\(.*\)"$/\1/p' | head -1)"
have="$(dx --version | awk '{print $2}')"
[ "$locked" = "$have" ] || { echo "web-bundle: dx $have on PATH, Cargo.lock has dioxus $locked (nix/dx.nix, devenv.nix)" >&2; exit 1; }
bindgen_locked="$(grep -A1 '^name = "wasm-bindgen"$' Cargo.lock | sed -n 's/^version = "\(.*\)"$/\1/p' | head -1)"
bindgen_have="$(wasm-bindgen --version | awk '{print $2}')"
[ "$bindgen_locked" = "$bindgen_have" ] || { echo "web-bundle: wasm-bindgen $bindgen_have on PATH, Cargo.lock has $bindgen_locked (devenv.nix)" >&2; exit 1; }

(cd apps/drive && dx bundle --release --locked --platform web --no-default-features --features web)
public="${CARGO_TARGET_DIR:-target}/dx/drive-app/release/web/public"

[ -s "$public/index.html" ] || { echo "web-bundle: no index.html in $public" >&2; exit 1; }
find "$public/assets" -maxdepth 1 -name '*.wasm' -print -quit | grep -q . || { echo "web-bundle: no .wasm under $public/assets" >&2; exit 1; }

# A brotli and a gzip copy beside every file, made afresh so none is stale.
find "$public" -type f \( -name '*.br' -o -name '*.gz' \) -delete
while IFS= read -r file; do
    brotli --best --force --keep "$file"
    gzip --best --force --keep --no-name "$file"
done < <(find "$public" -type f)

version="$(sed -n '/^\[workspace.package\]/,/^\[/{s/^version = "\(.*\)"/\1/p;}' Cargo.toml | head -1)"
archive="$out/drive-web-$version.tar.gz"
rm -f "$archive"
# The members at the archive's top (index.html, assets/...), no directory.
(cd "$public" && find . -mindepth 1 -maxdepth 1 -printf '%P\n' | sort | tar --owner=0 --group=0 --numeric-owner -czf "$archive" -T -)
echo "$archive"
