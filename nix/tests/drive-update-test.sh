#!/usr/bin/env bash
# shellcheck disable=SC2015,SC2016 # `check && ok || bad` (ok never fails); fake scripts in single quotes
# drive-update's logic against a fake GitHub (file:// URLs), a fake Nix (fake
# store paths), and a fake systemctl: no network, no store writes, no real
# services. `nix flake check` runs it (checks.<system>.drive-update); by hand:
#
#   bash nix/tests/drive-update-test.sh [path/to/drive-update.sh]
set -euo pipefail

here="$(cd "$(dirname "$0")" && pwd)"
updater="${1:-$here/../drive-update.sh}"
root="$(mktemp -d)"
trap 'rm -rf "$root"' EXIT

fakes="$root/fakes"
store="$root/store"     # store/<tag>/<package>/bin/...
svc="$root/svc"         # svc/<unit>.active, svc/<unit>.restarts
gh="$root/gh"           # gh/latest.json, gh/download/<tag>/...
state="$root/state"
mkdir -p "$fakes" "$store" "$svc" "$gh/download"

# nix build --no-link --print-out-paths ... REF#PKG...: the fake store's paths;
# a tag with store/<tag>/.uncached is not in the cache.
cat >"$fakes/nix" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[ "$1" = build ] || { echo "fake nix: only build" >&2; exit 1; }
for a in "$@"; do
  case "$a" in
  --max-jobs) seen_jobs=1 ;;
  *'#'*)
    [ "${seen_jobs:-}" = 1 ] || { echo "fake nix: built without --max-jobs 0" >&2; exit 1; }
    ref="${a%%#*}" pkg="${a#*#}" tag="${ref##*/}" tag="${tag%.tar.gz}"
    case "$ref" in tarball+https://github.com/*/archive/refs/tags/*) ;; *) echo "fake nix: unexpected ref $ref" >&2; exit 1 ;; esac
    [ -e "$FAKE_STORE/$tag/.uncached" ] && { echo "error: $tag is not in the cache and --max-jobs is 0" >&2; exit 1; }
    [ -d "$FAKE_STORE/$tag/$pkg" ] || { echo "error: no $pkg" >&2; exit 1; }
    echo "$FAKE_STORE/$tag/$pkg"
    ;;
  esac
done
EOF
# nix-store --add-root LINK --realise PATH
cat >"$fakes/nix-store" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[ "$1" = --add-root ] && [ "$3" = --realise ] || exit 1
ln -s "$4" "$2"
echo "$2"
EOF
# systemctl --user is-active|show|restart UNIT. A restart runs whatever
# `current` points at; a build with a `broken` file stops its units.
cat >"$fakes/systemctl" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[ "$1" = --user ] && shift
case "$1" in
is-active) [ "$2" = --quiet ] && shift; [ -e "$FAKE_SVC/$2.active" ] ;;
show) cat "$FAKE_SVC/$5.restarts" 2>/dev/null || echo 0 ;;
restart)
  echo "$2" >>"$FAKE_SVC/log"
  if [ -L "$FAKE_STATE/current" ] && [ -e "$FAKE_STATE/current/drive/broken" ]; then
    rm -f "$FAKE_SVC/$2.active"
  else
    touch "$FAKE_SVC/$2.active"
  fi
  ;;
*) exit 1 ;;
esac
EOF
chmod +x "$fakes"/*
# No /usr/bin/env in the Nix sandbox.
sed -i "1s|.*|#!$(command -v bash)|" "$fakes"/*

# release TAG [broken|uncached|nosmoke]: a fake release's store paths.
release() {
  local t="$1" d="$store/$1"
  mkdir -p "$d/drive/bin" "$d/drive-node/bin" "$d/drive-desktop/bin"
  if [ "${2:-}" = nosmoke ]; then
    printf '#!/bin/sh\nexit 1\n' >"$d/drive/bin/drive"
  else
    printf '#!/bin/sh\necho "drive %s $*"\n' "$t" >"$d/drive/bin/drive"
  fi
  printf '#!/bin/sh\necho "unknown flag $1" >&2\nexit 2\n' >"$d/drive-node/bin/drive-node"
  printf '#!/bin/sh\nexit 0\n' >"$d/drive-desktop/bin/drive-app"
  chmod +x "$d"/*/bin/*
  case "${2:-}" in
  broken) touch "$d/drive/broken" ;;
  uncached) touch "$d/.uncached" ;;
  esac
}
latest() { printf '{"tag_name": "%s", "draft": false, "prerelease": false}\n' "$1" >"$gh/latest.json"; }

export FAKE_STORE="$store" FAKE_SVC="$svc" FAKE_STATE="$state"
export PATH="$fakes:$PATH"
unset JOURNAL_STREAM
base_env=(
  DRIVE_UPDATE_API="file://$gh/latest.json"
  DRIVE_UPDATE_WEB="file://$gh/web/none"
  DRIVE_UPDATE_DOWNLOAD_BASE="file://$gh/download"
  DRIVE_UPDATE_STATE="$state"
  DRIVE_UPDATE_PACKAGES="drive drive-node drive-desktop"
  DRIVE_UPDATE_UNITS="server=t-server mount=t-mount desktop=t-desktop"
  DRIVE_UPDATE_PINNED="drive=$store/pinned/drive drive-node=$store/pinned/drive-node drive-desktop=$store/pinned/drive-desktop"
  DRIVE_UPDATE_HEALTH_TIMEOUT=2
  DRIVE_UPDATE_SETTLE=0
  DRIVE_UPDATE_KEEP=2
)

fails=0
# shellcheck disable=SC2086 # CMD is words on purpose
run() { env "${base_env[@]}" "$@" bash "$updater" ${CMD:-check} >"$root/out" 2>&1; }
ok() { echo "ok   $*"; }
bad() {
  echo "FAIL $*"
  sed 's/^/     | /' "$root/out"
  fails=$((fails + 1))
}
expect() { # expect DESCRIPTION EXIT-STATUS GREP-PATTERN [env...]
  local what="$1" want="$2" pat="$3" rc=0
  shift 3
  run "$@" || rc=$?
  if [ "$rc" -ne "$want" ]; then bad "$what (exit $rc, wanted $want)"; return; fi
  if ! grep -qE "$pat" "$root/out"; then bad "$what (no /$pat/ in the log)"; return; fi
  ok "$what"
}
is_current() { [ "$(basename "$(readlink "$state/current" 2>/dev/null)")" = "$1" ] && ok "current is ${1:-unset}" || { bad "current is $(readlink "$state/current" || echo unset), wanted $1"; }; }
restarts() { local n; n="$(wc -l <"$svc/log" 2>/dev/null || echo 0)"; [ "$n" -eq "$1" ] && ok "$1 restarts" || bad "$n restarts, wanted $1"; : >"$svc/log"; }

touch "$svc/t-server.active" "$svc/t-mount.active" "$svc/t-desktop.active"
release pinned

echo "# first run: no current, the latest release is staged and applied"
release v26.11.20
latest v26.11.20
expect "applies v26.11.20" 0 "now at v26.11.20 \(was the pinned package\)"
is_current v26.11.20
restarts 3
[ "$(readlink "$state/versions/v26.11.20/drive")" = "$store/v26.11.20/drive" ] && ok "GC root for drive" || bad "GC root for drive"

echo "# restart order: server, then mount, then desktop"
release v26.11.21
latest v26.11.21
run || true
[ "$(tr '\n' ' ' <"$svc/log")" = "t-server t-mount t-desktop " ] && ok "order" || bad "order: $(tr '\n' ' ' <"$svc/log")"
: >"$svc/log"
is_current v26.11.21

echo "# up to date"
expect "nothing to do" 0 "up to date at v26.11.21"
restarts 0

echo "# a release that fails its health check rolls back"
release v26.11.22 broken
latest v26.11.22
expect "v26.11.22 is rolled back" 1 "v26.11.22 failed its health check: t-server is not running; rolling back to v26.11.21"
grep -q "rolled back to v26.11.21; healthy" "$root/out" && ok "rollback healthy" || bad "rollback healthy"
is_current v26.11.21
[ -f "$state/versions/v26.11.22/failed" ] && ok "failed marker" || bad "failed marker"
[ ! -e "$state/versions/v26.11.22/drive" ] && ok "failed version's roots dropped" || bad "failed version's roots kept"
: >"$svc/log"
touch "$svc/t-server.active" "$svc/t-mount.active" "$svc/t-desktop.active"
expect "a failed release is not tried again" 0 "v26.11.22 failed its health check .*not tried again"
restarts 0

echo "# the server must answer /health, not just run"
mkdir -p "$root/srv"
release v26.11.29
latest v26.11.29
expect "a server that does not answer is rolled back" 1 "t-server is not answering at file://$root/srv/health" DRIVE_UPDATE_SERVER_URL="file://$root/srv"
is_current v26.11.21
echo ok >"$root/srv/health"
CMD="forget-failed v26.11.29" run || true
expect "a server that answers" 0 "now at v26.11.29" DRIVE_UPDATE_SERVER_URL="file://$root/srv"
CMD=rollback run || true
is_current v26.11.21
rm -rf "$state/versions/v26.11.29" "$store/v26.11.29"
: >"$svc/log"

echo "# the one process (drive#215): one unit, checked as the server and the agent"
rm -f "$root/srv/health"
touch "$svc/t-drive.active"
release v26.11.28
latest v26.11.28
one=(DRIVE_UPDATE_UNITS="server+mount=t-drive desktop=t-desktop" DRIVE_UPDATE_SERVER_URL="file://$root/srv")
expect "its server not answering rolls it back" 1 "t-drive is not answering at file://$root/srv/health" "${one[@]}"
is_current v26.11.21
echo ok >"$root/srv/health"
CMD="forget-failed v26.11.28" run || true
: >"$svc/log"
expect "both answering" 0 "t-drive: healthy" "${one[@]}"
[ "$(tr '\n' ' ' <"$svc/log")" = "t-drive t-desktop " ] && ok "one restart for the one process" || bad "restarts: $(tr '\n' ' ' <"$svc/log")"
CMD=rollback run "${one[@]}" || true
is_current v26.11.21
rm -rf "$state/versions/v26.11.28" "$store/v26.11.28"
: >"$svc/log"

echo "# a release not in the binary cache is never built"
release v26.11.23 uncached
latest v26.11.23
expect "uncached release refused" 1 "could not be fetched \(nothing is compiled here\)"
is_current v26.11.21
[ ! -e "$state/versions/v26.11.23" ] && ok "nothing staged" || bad "partial stage left"

echo "# a release whose binary fails the smoke test is not staged"
release v26.11.24 nosmoke
latest v26.11.24
expect "smoke failure" 1 "drive help. failed"
is_current v26.11.21
restarts 0

echo "# window: staged outside it, applied inside it"
release v26.11.25
latest v26.11.25
expect "outside the window" 0 "staged; it is applied in the window 03:00-05:00" DRIVE_UPDATE_RESTART=window DRIVE_UPDATE_NOW=12:00
is_current v26.11.21
[ -f "$state/versions/v26.11.25/.complete" ] && ok "staged" || bad "not staged"
expect "inside the window" 0 "now at v26.11.25" DRIVE_UPDATE_RESTART=window DRIVE_UPDATE_NOW=03:30
is_current v26.11.25
expect "window across midnight" 0 "up to date" DRIVE_UPDATE_RESTART=window DRIVE_UPDATE_WINDOW=23:00-02:00 DRIVE_UPDATE_NOW=01:00
: >"$svc/log"

echo "# manual: staged, then drive-update apply"
release v26.11.26
latest v26.11.26
expect "manual stages" 0 "drive-update apply. switches to it" DRIVE_UPDATE_RESTART=manual
is_current v26.11.25
CMD=apply expect "apply" 0 "now at v26.11.26" DRIVE_UPDATE_RESTART=manual
is_current v26.11.26
restarts 3

echo "# keep: 2 previous versions"
release v26.11.27
latest v26.11.27
expect "v26.11.27" 0 "now at v26.11.27"
kept="$(cd "$state/versions" && for d in v*; do [ -e "$d/drive" ] && echo "$d"; done | tr '\n' ' ')"
[ "$kept" = "v26.11.25 v26.11.26 v26.11.27 " ] && ok "kept $kept" || bad "kept $kept"
: >"$svc/log"

echo "# rollback by hand"
CMD=rollback expect "rollback" 0 "now at v26.11.26"
is_current v26.11.26
expect "the rolled-back release is not tried again" 0 "v26.11.27 failed its health check \(rolled back by hand\)"
CMD="forget-failed v26.11.27" expect "forget-failed" 0 "will be tried again"
expect "tried again" 0 "now at v26.11.27"
: >"$svc/log"

echo "# a pinned version is installed even when older, and latest is ignored"
expect "pin v26.11.25" 0 "now at v26.11.25" DRIVE_UPDATE_VERSION=v26.11.25
is_current v26.11.25
latest v26.11.30
expect "pinned stays" 0 "pinned to v26.11.25; it runs" DRIVE_UPDATE_VERSION=v26.11.25
expect "bad pin" 1 "not vYY.M.MICRO" DRIVE_UPDATE_VERSION='main; rm -rf /'
: >"$svc/log"

echo "# the same build as what runs needs no restart"
rm -f "$state/current"
mkdir -p "$store/v26.11.30"
for p in drive drive-node drive-desktop; do ln -s "$store/pinned/$p" "$store/v26.11.30/$p"; done
# The fake store link resolves to the pinned path.
expect "same build" 0 "same build as the pinned package"
restarts 0
is_current v26.11.30

echo "# a bad tag from the API is refused"
printf '{"tag_name": "v1.2.3;echo", "draft": false}\n' >"$gh/latest.json"
expect "bad tag" 1 "not vYY.M.MICRO"
printf '{"tag_name": "v26.12.0", "prerelease": true}\n' >"$gh/latest.json"
expect "pre-release refused" 1 "pre-release"
rm -f "$gh/latest.json"
expect "GitHub unreachable" 1 "could not ask GitHub"

echo "# macOS: the release tarball, checked against SHA256SUMS"
release v26.12.1 uncached
latest v26.12.1
tb="$root/tb/drive-26.12.1-aarch64-apple-darwin"
mkdir -p "$tb" "$gh/download/v26.12.1"
cp "$store/pinned/drive/bin/drive" "$tb/drive"
printf '#!/bin/sh\necho "drive tarball $*"\n' >"$tb/drive"
cp "$store/pinned/drive-node/bin/drive-node" "$tb/drive-node"
chmod +x "$tb"/*
tar -C "$root/tb" -czf "$gh/download/v26.12.1/drive-26.12.1-aarch64-apple-darwin.tar.gz" drive-26.12.1-aarch64-apple-darwin
(cd "$gh/download/v26.12.1" && echo "0000000000000000000000000000000000000000000000000000000000000000  ./drive-26.12.1-aarch64-apple-darwin.tar.gz" >SHA256SUMS)
tenv=(DRIVE_UPDATE_TARBALL=auto DRIVE_UPDATE_TARGET=aarch64-apple-darwin DRIVE_UPDATE_PACKAGES="drive drive-node" DRIVE_UPDATE_PINNED="drive=$store/pinned/drive drive-node=$store/pinned/drive-node")
expect "a wrong checksum is refused" 1 "SHA-256 .* SHA256SUMS says 0000" "${tenv[@]}"
is_current v26.11.30
(cd "$gh/download/v26.12.1" && sha256sum ./drive-26.12.1-aarch64-apple-darwin.tar.gz >SHA256SUMS)
expect "the tarball is used" 0 "now at v26.12.1" "${tenv[@]}"
[ "$("$state/current/drive/bin/drive" x)" = "drive tarball x" ] && ok "current runs the tarball's drive" || bad "current's drive"

echo "# status"
CMD=status expect "status" 0 "running:  v26.12.1"

echo "# GitHub's API rate-limited: github.com's redirect names the release"
release v26.12.2
mkdir -p "$gh/web/releases/tag" && touch "$gh/web/releases/tag/v26.12.2"
expect "the API refused, github.com named it" 0 "asking file://.*now at v26.12.2|now at v26.12.2" DRIVE_UPDATE_API="file://$root/nope" DRIVE_UPDATE_WEB="file://$gh/web/releases/tag/v26.12.2"
grep -q "rate-limited" "$root/out" && ok "the fallback is said" || bad "the fallback is said"
touch "$gh/web/releases.html"
expect "a page that names no release" 1 "did not name the latest release" DRIVE_UPDATE_API="file://$root/nope" DRIVE_UPDATE_WEB="file://$gh/web/releases.html"

if [ "$fails" -gt 0 ]; then
  echo "$fails failed"
  exit 1
fi
echo "all passed"
