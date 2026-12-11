# What the bundle scripts share (sourced, not run).
#
# The app builds are `dx bundle`, configured in apps/drive/Dioxus.toml; these
# scripts only add what dx doesn't do. dx is dioxus-cli 0.8.0-alpha.3, the
# version of the dioxus crate Cargo.lock names: $DX if set, else `dx` on PATH
# when it is that version (on airlock, the one macos/bundle-app.sh uses).

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
DX_VERSION="0.8.0-alpha.3"

# rustup's cargo: the Mac's release builds take the toolchain from
# rust-toolchain.toml (the fleet's pin), not from a dev shell, which Drive's
# devenv cannot enter on macOS (FUSE).
use_rustup() {
    export PATH="$HOME/.cargo/bin:$PATH"
    command -v cargo >/dev/null || { echo "no rustup cargo on this host" >&2; exit 1; }
}

# The dx to bundle with, on stdout.
find_dx() {
    local candidate
    for candidate in "${DX:-}" "$(command -v dx || true)"; do
        [ -n "$candidate" ] && [ -x "$candidate" ] || continue
        if "$candidate" --version 2>/dev/null | grep -q "^dioxus $DX_VERSION"; then
            echo "$candidate"
            return 0
        fi
    done
    echo "no dioxus-cli $DX_VERSION: set DX to one" >&2
    return 1
}

# [workspace.package] version, as the app shows it.
app_version() {
    if [ -n "${VERSION:-}" ]; then echo "$VERSION"
    else awk '/^\[workspace.package\]/{p=1;next} /^\[/{p=0} p && /^version *=/{gsub(/[" ]/,"",$0); sub(/version=/,"",$0); print; exit}' "$ROOT/Cargo.toml"
    fi
}
