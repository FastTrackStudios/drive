#!/usr/bin/env bash
# Drive for iPhone: `dx bundle --platform ios` (apps/drive/Dioxus.toml's [ios]
# and [ios.plist] hold the Info.plist keys), plus what dx doesn't do.
# `just bundle-ios sim|device`. Needs a Mac with Xcode.
#
#   sim          a debug .app for the simulator, signed ad hoc
#   sim-release  the same, built release
#   device       a release .app for a phone; TestFlight's signing step signs it
#   check        no .app: only whether the phone's app compiles (every release
#                asks before it is tagged, scripts/release.sh)
#
# Prints the .app's path last (`check` prints none).
#
# What dx doesn't do, and this does:
#   - Xcode's compilers: nix's stdenv (and a Nix profile on PATH) can put
#     another cc and SDK ahead of Xcode's, so an iOS build gets the real
#     xcrun first on PATH, SDKROOT/DEVELOPER_DIR unset, and the C compiler
#     and linker for each iOS target the Xcode SDK's clang (written into
#     target/bin-ios);
#   - the icon catalog (ACTOOL_DEVELOPER_DIR picks the Xcode for it): dx's
#     `[bundle] icon` is not an asset catalog, so
#     apps/drive/bundle/ios/Assets.xcassets is compiled into the .app
#     (AppIcon, LaunchBackground) with `actool`;
#   - CFBundleShortVersionString = MARKETING_VER (default: the workspace
#     version) and CFBundleVersion = BUILD_NO (default: unix time);
#   - the simulator's ad hoc signature, after those edits.
set -euo pipefail
# shellcheck source=lib.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib.sh"
use_rustup

mode="${1:-sim}"
case "$mode" in
    sim) target=aarch64-apple-ios-sim; profile=debug; flags=(); sdk=iphonesimulator ;;
    sim-release) target=aarch64-apple-ios-sim; profile=release; flags=(--release); sdk=iphonesimulator ;;
    device) target=aarch64-apple-ios; profile=release; flags=(--release); sdk=iphoneos ;;
    check) target=aarch64-apple-ios ;;
    *) echo "usage: $0 sim|sim-release|device|check" >&2; exit 2 ;;
esac
[ "$mode" = check ] || dx="$(find_dx)"
rustup target add "$target" >&2

bin_ios="$ROOT/target/bin-ios"
mkdir -p "$bin_ios"
ln -sf /usr/bin/xcrun "$bin_ios/xcrun"
for s in iphoneos iphonesimulator; do
    for cc in clang clang++; do
        printf '#!/bin/sh\nexec /usr/bin/env -u SDKROOT -u DEVELOPER_DIR /usr/bin/xcrun --sdk %s %s "$@"\n' "$s" "$cc" > "$bin_ios/$cc-$s"
        chmod +x "$bin_ios/$cc-$s"
    done
done
export PATH="$bin_ios:$PATH"
unset DEVELOPER_DIR SDKROOT
export IPHONEOS_DEPLOYMENT_TARGET=16.0
export CARGO_TARGET_AARCH64_APPLE_IOS_LINKER="$bin_ios/clang-iphoneos"
export CARGO_TARGET_AARCH64_APPLE_IOS_SIM_LINKER="$bin_ios/clang-iphonesimulator"
export CC_aarch64_apple_ios="$bin_ios/clang-iphoneos"
export CXX_aarch64_apple_ios="$bin_ios/clang++-iphoneos"
export CC_aarch64_apple_ios_sim="$bin_ios/clang-iphonesimulator"
export CXX_aarch64_apple_ios_sim="$bin_ios/clang++-iphonesimulator"

if [ "$mode" = check ]; then
    cd "$ROOT"
    exec cargo check --locked --target "$target" -p drive-app --no-default-features --features mobile
fi

# Where dx writes the bundle: under CARGO_TARGET_DIR when the runner sets one
# (its build disk), else this checkout's target/.
target_dir="${CARGO_TARGET_DIR:-$ROOT/target}"
out="$target_dir/dx/drive-app/$profile/ios"
# The last build's bundle must not stand in for this one's.
rm -rf "$out"

cd "$ROOT/apps/drive"
# What it calls itself to the node.
export DRIVE_APP_VERSION="${MARKETING_VER:-$(app_version)}"
DX_NO_RUSTC_WRAPPER=1 "$dx" bundle --platform ios --target "$target" --package-types ios \
    --package drive-app --bin drive-app --no-default-features --features mobile ${flags[@]+"${flags[@]}"} >&2

app="$(find "$out" -maxdepth 1 -name '*.app' -type d 2>/dev/null | head -1)"
[ -n "$app" ] || { echo "no .app under $out" >&2; exit 1; }

# The icon and the launch colour: compiled from the catalog into Assets.car,
# and the icon's name into Info.plist.
# ACTOOL_DEVELOPER_DIR names another Xcode for this one step: a macOS newer
# than the Xcode's simulator SDK can make its actool abort before writing
# Assets.car (TestFlight then rejects the app, 90022/90023/91111).
partial="$(mktemp)"
actool_env=()
[ -z "${ACTOOL_DEVELOPER_DIR:-}" ] || actool_env=(env "DEVELOPER_DIR=$ACTOOL_DEVELOPER_DIR")
${actool_env[@]+"${actool_env[@]}"} xcrun --sdk "$sdk" actool "$ROOT/apps/drive/bundle/ios/Assets.xcassets" \
    --compile "$app" --platform "$sdk" --minimum-deployment-target 16.0 \
    --app-icon AppIcon --target-device iphone --target-device ipad \
    --output-partial-info-plist "$partial" >&2 || true
plist="$app/Info.plist"
pb=/usr/libexec/PlistBuddy
$pb -c "Merge $partial" "$plist" 2>/dev/null || true
rm -f "$partial"

$pb -c "Set :CFBundleVersion ${BUILD_NO:-$(date +%s)}" "$plist"
$pb -c "Set :CFBundleShortVersionString ${MARKETING_VER:-$(app_version)}" "$plist"
$pb -c "Set :CFBundleIdentifier app.fasttrackstudio.drive" "$plist"
plutil -lint "$plist" >/dev/null

if [ "$target" = aarch64-apple-ios-sim ]; then
    codesign --force --sign - --timestamp=none "$app" >/dev/null
fi
echo "$app"
