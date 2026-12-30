#!/usr/bin/env bash
# The Apple half of a Drive release (.github/workflows/drive-ios.yml): the
# version an upload carries, its build number, the tag guard, and the line it
# adds to the tag's GitHub Release. Ported from Task's script of the same name.
#
#   scripts/apple-release.sh version        the marketing version (CFBundleShortVersionString)
#   scripts/apple-release.sh build-number   the build number (CFBundleVersion) for an upload now
#   scripts/apple-release.sh check-build N  refuse a build number App Store Connect would reject
#   scripts/apple-release.sh tag-guard      the ref is a release tag, and it is the workspace version
#   scripts/apple-release.sh note APP VER BUILD
#                                           add "APP: VER (build BUILD), <run>" to the
#                                           tag's GitHub Release notes (CI, after an upload)
#
# MARKETING VERSION = `[workspace.package] version`, which a release build has
# stamped with the tag's version (scripts/release.sh stamp). On `main` that is
# `0.1.0`, not a release: a build from a branch (the owner's TestFlight build
# before a release is cut) is then the latest release's version, so it reads
# as the Drive the owner runs elsewhere. VERSION overrides both.
#
# BUILD NUMBER: the UTC unix time, in seconds, at which the workflow computed
# it. Global and ever-increasing across versions, so several uploads a day (and
# a rebuild of the same tag) just work. It fits in 32 bits until 2106.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$ROOT"

die() { echo "apple-release: $*" >&2; exit 1; }

# Digits and dots only (Apple), three fields, no zero padding (Cargo):
# 26.12.0 yes; 26.01.0, 26.12.0-rc.1, 26.12 no.
is_apple_version() { [[ "$1" =~ ^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$ ]]; }

# The workspace version, as Cargo.toml's [workspace.package] has it.
workspace_version() {
    awk '/^\[workspace.package\]/{p=1;next} /^\[/{p=0} p && /^version *=/{gsub(/[" ]/,"",$0); sub(/version=/,"",$0); print; exit}' Cargo.toml
}

# The newest release's version (v26.12.4 -> 26.12.4), from the remote's tags:
# no objects are fetched. Empty when there is none or the remote is out of reach.
latest_release_version() {
    git ls-remote --tags --refs "${DRIVE_REMOTE:-origin}" 'v[0-9]*.[0-9]*.[0-9]*' 2>/dev/null \
        | sed -E 's#.*refs/tags/v##' \
        | grep -E '^[0-9]+\.[0-9]+\.[0-9]+$' \
        | sort -t. -k1,1n -k2,2n -k3,3n \
        | tail -1
}

# 2026-01-01T00:00:00Z: a build number at or below this floor can only be a
# mistake (a clock reset, or a counter from some other scheme).
BUILD_FLOOR=1767225600

cmd_version() {
    local v
    if [ -n "${VERSION:-}" ]; then
        v="$VERSION"
    else
        v="$(workspace_version)"
        [ -n "$v" ] || die "no [workspace.package] version in Cargo.toml"
        # Unstamped: not a release, so the latest release's version.
        if [ "$v" = 0.1.0 ]; then
            v="$(latest_release_version)"
            [ -n "$v" ] || v="$(workspace_version)"
        fi
    fi
    is_apple_version "$v" || die "version '$v' is not an Apple marketing version (X.Y.Z, digits only, no leading zeros)"
    echo "$v"
}

cmd_build_number() {
    local n
    n="$(date -u +%s)"
    [ "$n" -gt "$BUILD_FLOOR" ] || die "clock says $n, below the builds App Store Connect holds: fix the clock"
    echo "$n"
}

# Called by the build scripts on an explicit BUILD_NO override.
cmd_check_build() {
    local n="${1:?check-build needs a number}"
    [[ "$n" =~ ^[1-9][0-9]*$ ]] || die "BUILD_NO '$n' is not a positive integer"
    [ "$n" -gt "$BUILD_FLOOR" ] || die "BUILD_NO $n is below the unix-time builds App Store Connect holds; use scripts/apple-release.sh build-number"
}

# A tag's build is the tag's version (stamped into the checkout first).
cmd_tag_guard() {
    local v
    v="$(workspace_version)"
    case "${GITHUB_REF:-}" in
        refs/tags/v*) [ "${GITHUB_REF#refs/tags/}" = "v$v" ] || die "tag ${GITHUB_REF#refs/tags/} but the workspace version is $v: stamp first" ;;
        *) die "the tag guard runs on a release tag (ref is '${GITHUB_REF:-none}')" ;;
    esac
    is_apple_version "$v" || die "workspace version '$v' is not an Apple marketing version"
    echo "apple-release: tag ${GITHUB_REF#refs/tags/} is the workspace version"
}

# One line per app per upload in the tag's Release. `gh release edit` replaces
# the whole body: write, wait, re-read, and write again if the line was lost to
# a concurrent writer.
cmd_note() {
    local app="${1:?note APP VERSION BUILD}" ver="${2:?}" build="${3:?}"
    local tag repo run line body tries waited=0 wait="${NOTE_WAIT:-600}"
    case "${GITHUB_REF:-}" in
        refs/tags/v*) tag="${GITHUB_REF#refs/tags/}" ;;
        *) die "note runs on a v* tag (ref is '${GITHUB_REF:-none}')" ;;
    esac
    repo="${GITHUB_REPOSITORY:-FastTrackStudios/drive}"
    run="${GITHUB_SERVER_URL:-https://github.com}/$repo/actions/runs/${GITHUB_RUN_ID:-0}"
    line="- $app: $ver (build $build), $run"

    until gh release view "$tag" --repo "$repo" >/dev/null 2>&1; do
        if [ "$waited" -ge "$wait" ]; then
            echo "::warning::no GitHub Release $tag after ${wait}s; add this line to its notes by hand: $line"
            [ -z "${GITHUB_STEP_SUMMARY:-}" ] || echo "Release $tag missing; its line: \`$line\`" >> "$GITHUB_STEP_SUMMARY"
            return 0
        fi
        sleep 60; waited=$((waited + 60))
    done

    for tries in 1 2 3; do
        body="$(gh release view "$tag" --repo "$repo" --json body -q .body)"
        if grep -qxF -- "$line" <<<"$body"; then
            echo "apple-release: $tag notes carry: $line"
            return 0
        fi
        grep -qx '### Apple builds' <<<"$body" || body+=$'\n\n### Apple builds'
        printf '%s\n%s\n' "$body" "$line" > "${RUNNER_TEMP:-/tmp}/apple-note.md"
        gh release edit "$tag" --repo "$repo" --notes-file "${RUNNER_TEMP:-/tmp}/apple-note.md" >/dev/null
        sleep $((${NOTE_SETTLE:-5} + RANDOM % 10 + tries))
    done
    body="$(gh release view "$tag" --repo "$repo" --json body -q .body)"
    grep -qxF -- "$line" <<<"$body" || die "could not keep '$line' in the $tag notes"
    echo "apple-release: $tag notes carry: $line"
}

# `self-test`: the version rules, with no network and no tags.
cmd_self_test() {
    is_apple_version 26.12.0 || die "26.12.0 should be a version"
    ! is_apple_version 26.01.0 || die "26.01.0 should not be (zero padded)"
    ! is_apple_version 26.12 || die "26.12 should not be"
    ! is_apple_version 26.12.0-rc.1 || die "26.12.0-rc.1 should not be"
    [ "$(VERSION=26.12.5 cmd_version)" = 26.12.5 ] || die "VERSION should win"
    ( DRIVE_REMOTE=/nonexistent; [ -z "$(latest_release_version)" ] ) || die "no remote, no release"
    local n; n="$(cmd_build_number)"
    [ "$n" -gt "$BUILD_FLOOR" ] || die "build number below the floor"
    ( cmd_check_build 5 ) 2>/dev/null && die "a small build number should be refused"
    echo "apple-release: self-test ok"
}

case "${1:-}" in
    version) shift; cmd_version ;;
    build-number) shift; cmd_build_number ;;
    check-build) shift; cmd_check_build "$@" ;;
    tag-guard) shift; cmd_tag_guard ;;
    note) shift; cmd_note "$@" ;;
    self-test) shift; cmd_self_test ;;
    *) echo "usage: scripts/apple-release.sh version | build-number | check-build N | tag-guard | note APP VERSION BUILD | self-test" >&2; exit 2 ;;
esac
