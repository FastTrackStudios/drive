#!/usr/bin/env bash
# Drive for iPhone, built, signed for the App Store and (when asked) uploaded
# to TestFlight. Ported from Task's scripts/bundle/testflight.sh, keeping its
# proven signing and upload steps; the build itself is scripts/bundle/ios.sh
# (`dx bundle`), so a dev build and a TestFlight build are one build.
#
#   scripts/bundle/testflight.sh            build, sign, package; upload when UPLOAD=1
#
#   UPLOAD=1        upload the IPA with altool (default 0: build and sign only,
#                   which proves the whole path short of Apple's inbox)
#   MARKETING_VER   CFBundleShortVersionString (default: scripts/apple-release.sh version)
#   BUILD_NO        CFBundleVersion (default: unix seconds, scripts/apple-release.sh)
#   PROFILE_NAME    the App Store profile's name: Drive's own, never Task's or
#                   Studio's ("Drive App Store"; a build-only run uses
#                   "Drive App Store Build", so it cannot replace the one an
#                   upload is signing with)
#   KEYCHAIN, KEYCHAIN_PW
#                   the signing keychain: fts-build.keychain on the headless Mac
#                   (the same one Task signs with); default the login one
#   XCODE_DIR       Xcode's Contents/Developer, when xcode-select's is not the one
#   ACTOOL_DEVELOPER_DIR
#                   the Xcode whose actool compiles the icon catalog (ios.sh)
#   SKIP_BUILD=1    sign and package the .app already built, to iterate on this half
#
# Needs a Mac with Xcode, rustup, dx (DX), ruby, openssl, and the App Store
# Connect API key in ~/.appstoreconnect (config.env: ASC_KEY_ID, ASC_ISSUER_ID,
# ASC_KEY_PATH, exported). The key never leaves that machine; nothing here
# prints it.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
APPLE="$ROOT/scripts/apple"
cd "$ROOT"

# Every scratch dir, removed on exit (success or failure): an IPA payload is
# hundreds of MB and leaking them filled the build disk once.
TMP_DIRS=()
cleanup_tmp() { [ ${#TMP_DIRS[@]} -eq 0 ] || rm -rf "${TMP_DIRS[@]}"; }
trap cleanup_tmp EXIT
SCRATCH="$(mktemp -d)"
TMP_DIRS+=("$SCRATCH")

BUNDLE_ID=app.fasttrackstudio.drive
PROFILE_NAME="${PROFILE_NAME:-Drive App Store}"
UPLOAD="${UPLOAD:-0}"

[ -f "$HOME/.appstoreconnect/config.env" ] || {
    echo "ERROR: ~/.appstoreconnect/config.env is missing on this machine (the App Store Connect API key)." >&2
    exit 1
}
# shellcheck disable=SC1091
source "$HOME/.appstoreconnect/config.env"

# Signing keychain. On a headless box set KEYCHAIN + KEYCHAIN_PW to the
# dedicated keychain setup-keychain.sh provisioned: over SSH the login keychain
# can't be used for codesign (errSecInternalComponent).
KEYCHAIN="${KEYCHAIN:-login.keychain-db}"
KEYCHAIN_PW="${KEYCHAIN_PW:-}"
if [ -n "$KEYCHAIN_PW" ]; then
    security unlock-keychain -p "$KEYCHAIN_PW" "$KEYCHAIN"
    security list-keychains -d user -s "$KEYCHAIN" login.keychain-db >/dev/null 2>&1 || true
fi

# The distribution signing identity is the team's, in the keychain Task's
# builds sign with (scripts/apple/setup-keychain.sh, there). It is not made
# here: a second certificate on a shared keychain would not be Task's to use.
SIGN_ID="$(security find-identity -v -p codesigning "$KEYCHAIN" \
    | awk -F'"' '/Apple Distribution/{print $2; exit}')"
[ -n "$SIGN_ID" ] || { echo "ERROR: no valid Apple Distribution identity in $KEYCHAIN (expired or missing; only the owner can renew it, as for Task)." >&2; exit 1; }
echo "=== distribution identity: $SIGN_ID (keychain: $KEYCHAIN) ==="

echo "=== App Store provisioning profile ($PROFILE_NAME) ==="
PROFILE="$(ruby "$APPLE/mint-app-store-profile.rb" "$BUNDLE_ID" "$PROFILE_NAME" | tee /dev/stderr | awk -F= '/PROFILE_PATH=/{print $2}')"
[ -n "$PROFILE" ] && [ -f "$PROFILE" ] || { echo "ERROR: no provisioning profile was minted." >&2; exit 1; }
echo "profile: $PROFILE"

BUILD_NO="${BUILD_NO:-$(bash "$ROOT/scripts/apple-release.sh" build-number)}"
bash "$ROOT/scripts/apple-release.sh" check-build "$BUILD_NO"
MARKETING_VER="${MARKETING_VER:-$(bash "$ROOT/scripts/apple-release.sh" version)}"
export BUILD_NO MARKETING_VER

echo "=== building release ($MARKETING_VER, build $BUILD_NO) ==="
out="${CARGO_TARGET_DIR:-$ROOT/target}/dx/drive-app/release/ios"
if [ "${SKIP_BUILD:-}" = "1" ] && ls -d "$out"/*.app >/dev/null 2>&1; then
    echo "SKIP_BUILD=1: reusing the existing app"
else
    # The last build's bundle must not survive a build that fails: the steps
    # below would sign and upload it under the new version.
    rm -rf "$out"
    # ios.sh prints the .app's path last; dx's own output goes to stderr.
    bash "$ROOT/scripts/bundle/ios.sh" device > "$SCRATCH/ios.out"
fi
APP="$(ls -d "$out"/*.app 2>/dev/null | head -1 || true)"
[ -n "$APP" ] && [ -d "$APP" ] || { echo "ERROR: the release build produced no .app under $out" >&2; exit 1; }
PLIST="$APP/Info.plist"
PB=/usr/libexec/PlistBuddy
echo "=== app bundle: $APP ==="

BUNDLE="$($PB -c 'Print :CFBundleIdentifier' "$PLIST")"
[ "$BUNDLE" = "$BUNDLE_ID" ] || { echo "ERROR: the app is $BUNDLE, the profile is for $BUNDLE_ID" >&2; exit 1; }

# One platform: dx leaves iPhoneOS and iPadOS, which Apple rejects (91177).
$PB -c "Delete :CFBundleSupportedPlatforms" "$PLIST" 2>/dev/null || true
$PB -c "Add :CFBundleSupportedPlatforms array" "$PLIST"
$PB -c "Add :CFBundleSupportedPlatforms:0 string iPhoneOS" "$PLIST"
$PB -c "Set :CFBundleShortVersionString $MARKETING_VER" "$PLIST"
$PB -c "Set :CFBundleVersion $BUILD_NO" "$PLIST"
$PB -c "Add :ITSAppUsesNonExemptEncryption bool false" "$PLIST" 2>/dev/null || true

# SDK build-metadata keys. Xcode's build writes these and dx does not; without
# them App Store Connect cannot tell which SDK built the binary and rejects the
# upload (90534). Read from the real Xcode, not the nix shell's SDK.
DEV="${XCODE_DIR:-$(env -u DEVELOPER_DIR /usr/bin/xcode-select -p)}"
SDK="$DEV/Platforms/iPhoneOS.platform/Developer/SDKs/iPhoneOS.sdk"
SDK_VER="$($PB -c 'Print :Version' "$SDK/SDKSettings.plist" 2>/dev/null || true)"
SDK_BUILD="$($PB -c 'Print :ProductBuildVersion' "$DEV/Platforms/iPhoneOS.platform/version.plist" 2>/dev/null || true)"
XCODE_ROOT="${DEV%/Contents/Developer}"
XCODE_BUILD="$($PB -c 'Print :ProductBuildVersion' "$XCODE_ROOT/Contents/version.plist" 2>/dev/null || true)"
XCODE_VER="$(env -u SDKROOT DEVELOPER_DIR="$DEV" xcodebuild -version 2>/dev/null | awk '/^Xcode/{print $2}' || true)"
# DTXcode = major*100 + minor*10 + patch, 4 digits (26.6 -> 2660).
DTXCODE="$(echo "$XCODE_VER" | awk -F. '{printf "%02d%d%d", $1, ($2==""?0:$2), ($3==""?0:$3)}')"
add_str() { $PB -c "Add :$1 string $2" "$PLIST" 2>/dev/null || $PB -c "Set :$1 $2" "$PLIST" 2>/dev/null || true; }
add_str DTPlatformName iphoneos
add_str DTPlatformVersion "$SDK_VER"
add_str DTPlatformBuild "$SDK_BUILD"
add_str DTSDKName "iphoneos${SDK_VER}"
add_str DTSDKBuild "$SDK_BUILD"
add_str DTXcode "$DTXCODE"
add_str DTXcodeBuild "$XCODE_BUILD"
add_str DTCompiler "com.apple.compilers.llvm.clang.1_0"
add_str BuildMachineOSBuild "$(sw_vers -buildVersion)"
echo "=== SDK metadata: iphoneos${SDK_VER} (${SDK_BUILD}), Xcode ${XCODE_VER} (${XCODE_BUILD}) ==="

# The icon: ios.sh compiled the catalog (Assets.car, CFBundleIcons). altool
# rejects an app without one (90022/90023/91111), minutes after the upload
# starts, so fail here with the reason instead.
if [ ! -f "$APP/Assets.car" ] || ! $PB -c "Print :CFBundleIcons" "$PLIST" >/dev/null 2>&1; then
    echo "ERROR: the app has no compiled icon catalog; altool would reject it." >&2
    echo "       Set ACTOOL_DEVELOPER_DIR to an Xcode whose actool works on this macOS." >&2
    exit 1
fi
# altool also wants CFBundleIconName at the top level (actool nests it).
$PB -c "Add :CFBundleIconName string AppIcon" "$PLIST" 2>/dev/null \
    || $PB -c "Set :CFBundleIconName AppIcon" "$PLIST" 2>/dev/null || true
plutil -lint "$PLIST" >/dev/null

echo "=== signing (distribution) ==="
cp "$PROFILE" "$APP/embedded.mobileprovision"
security cms -D -i "$PROFILE" > "$SCRATCH/prof.plist"
$PB -x -c "Print :Entitlements" "$SCRATCH/prof.plist" > "$SCRATCH/ent.plist"
# Nested code first, then the app.
find "$APP" \( -name "*.dylib" -o -name "*.framework" \) -print0 \
    | while IFS= read -r -d '' f; do codesign --force --keychain "$KEYCHAIN" --sign "$SIGN_ID" --timestamp "$f"; done
codesign --force --keychain "$KEYCHAIN" --sign "$SIGN_ID" --entitlements "$SCRATCH/ent.plist" --timestamp "$APP"
codesign --verify --deep --strict "$APP"

echo "=== packaging IPA ==="
WORK="$(mktemp -d)"
TMP_DIRS+=("$WORK")
mkdir -p "$WORK/Payload"
cp -R "$APP" "$WORK/Payload/"
IPA="$WORK/Drive.ipa"
# ditto, not zip: it keeps the _CodeSignature/CodeResources symlink altool needs.
# --norsrc --noextattr: no __MACOSX/ tree (a second one made the upload read as
# an app with no executable, ITMS 90207).
( cd "$WORK" && ditto -c -k --norsrc --noextattr --keepParent Payload "$IPA" )
echo "IPA: $(du -h "$IPA" | cut -f1), version $MARKETING_VER build $BUILD_NO"

if [ "$UPLOAD" != 1 ]; then
    echo "=== DONE (build only): signed and packaged, nothing uploaded (UPLOAD=$UPLOAD) ==="
    exit 0
fi

echo "=== uploading to TestFlight ==="
# In a clean environment: under the nix shell's variables altool's own
# unpacking of the IPA failed and the server saw an app with no executable (90207).
env -i HOME="$HOME" PATH=/usr/bin:/bin:/usr/sbin:/sbin TMPDIR="$WORK" \
    /usr/bin/xcrun altool --upload-app -t ios -f "$IPA" \
    --apiKey "$ASC_KEY_ID" --apiIssuer "$ASC_ISSUER_ID"
echo "=== DONE: build $BUILD_NO uploaded; it appears in TestFlight after Apple processes it (~5-15 min) ==="
