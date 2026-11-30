#!/usr/bin/env bash
# drive-update: keep this machine's Drive on the latest published release.
#
#   drive-update [check]          what the timer runs: stage the latest release
#                                 (or the pinned one), and apply it when the
#                                 restart policy allows
#   drive-update apply            apply the staged release now, whatever the policy
#   drive-update rollback         go back to the previous version
#   drive-update forget-failed V  try V again although its health check failed
#   drive-update status           what runs, what is staged, what is kept
#
# The Nix modules (nix/hm-module.nix, nix/darwin-module.nix) install it with
# its settings in the environment (DRIVE_UPDATE_*, below). Docs: docs/nix.md.
#
# The state, under DRIVE_UPDATE_STATE (~/.local/state/drive):
#   versions/<tag>/<package>   GC roots of a release's store paths (or, from a
#                              release tarball, its unpacked binaries)
#   versions/<tag>/.complete   fetched and smoke-tested
#   versions/<tag>/failed      its health check failed (why, and when)
#   current -> versions/<tag>  what the services run; without it they run
#                              the package the Nix config pins
#
# A release is the latest PUBLISHED GitHub Release: the release workflow
# publishes one only after every job passed, so a tag alone is not enough.
# Its packages come from the binary cache only (never compiled here).
set -euo pipefail

repo="${DRIVE_UPDATE_REPO:-FastTrackStudios/drive}"
api="${DRIVE_UPDATE_API:-https://api.github.com/repos/$repo/releases/latest}"
# The release's packages are named by its source. Empty (the default): the
# tag's tarball from github.com, which GitHub's API rate limit (60 an hour
# per address, unauthenticated) doesn't apply to, unlike a github: flake
# ref; both give the same store paths, which the binary cache holds.
flake="${DRIVE_UPDATE_FLAKE:-}"
# When the API refuses (rate-limited), github.com's own redirect names the
# latest published release (never a draft or pre-release).
web="${DRIVE_UPDATE_WEB:-https://github.com/$repo/releases/latest}"
download="${DRIVE_UPDATE_DOWNLOAD_BASE:-https://github.com/$repo/releases/download}"
state="${DRIVE_UPDATE_STATE:-${XDG_STATE_HOME:-$HOME/.local/state}/drive}"
pin="${DRIVE_UPDATE_VERSION:-}"
packages="${DRIVE_UPDATE_PACKAGES:-drive}"
# Restart order: "kind=unit" words, kind one of server, mount, desktop, or
# several joined by + (server+mount: the one process, drive#215).
units="${DRIVE_UPDATE_UNITS:-}"
manager="${DRIVE_UPDATE_MANAGER:-systemd-user}" # systemd-user | launchd-gui | launchd-system
policy="${DRIVE_UPDATE_RESTART:-immediate}"     # immediate | window | manual
window="${DRIVE_UPDATE_WINDOW:-03:00-05:00}"
keep="${DRIVE_UPDATE_KEEP:-2}"
server_url="${DRIVE_UPDATE_SERVER_URL:-}"
agent_dir="${DRIVE_UPDATE_AGENT_DIR:-}"
# "package=/nix/store/..." words: what the Nix config pins (the fallback).
pinned="${DRIVE_UPDATE_PINNED:-}"
# auto: from the release tarball (checked against SHA256SUMS) when the
# binary cache has no package for this system; never: the cache or nothing.
tarball="${DRIVE_UPDATE_TARBALL:-never}"
target="${DRIVE_UPDATE_TARGET:-}"
# 1: also install Drive.app (macOS) from the release's zip.
app="${DRIVE_UPDATE_APP:-0}"
app_dest="${DRIVE_UPDATE_APP_DEST:-/Applications}"
token_file="${DRIVE_UPDATE_TOKEN_FILE:-}"
health_timeout="${DRIVE_UPDATE_HEALTH_TIMEOUT:-60}"
settle="${DRIVE_UPDATE_SETTLE:-5}"
nix_cmd="${DRIVE_UPDATE_NIX:-nix}"
nix_store_cmd="${DRIVE_UPDATE_NIX_STORE:-nix-store}"
systemctl_cmd="${DRIVE_UPDATE_SYSTEMCTL:-systemctl}"
launchctl_cmd="${DRIVE_UPDATE_LAUNCHCTL:-launchctl}"

versions="$state/versions"
current="$state/current"

# One line per check, at the journal's priority when it is the journal.
log() {
  local level=6
  case "$1" in
  error) level=3 && shift ;;
  warn) level=4 && shift ;;
  info) shift ;;
  esac
  if [ -n "${JOURNAL_STREAM:-}" ]; then
    printf '<%d>drive-update: %s\n' "$level" "$*" >&2
  else
    printf 'drive-update: %s\n' "$*" >&2
  fi
}
die() {
  log error "$*"
  exit 1
}

valid_tag() { [[ "$1" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]]; }

# newer A B: tag A is a later version than tag B (B may be empty).
newer() {
  [ -z "$2" ] && return 0
  [ "$1" = "$2" ] && return 1
  [ "$(printf '%s\n%s\n' "${1#v}" "${2#v}" | sort -V | tail -1)" = "${1#v}" ]
}

token() {
  if [ -n "$token_file" ] && [ -r "$token_file" ]; then
    tr -d '[:space:]' <"$token_file"
  fi
}

current_tag() {
  if [ -L "$current" ]; then
    basename "$(readlink "$current")"
  fi
}

# The previous good version: the newest kept one below the current, not failed.
previous_tag() {
  local cur="$1" t
  for t in $(kept_tags | sort -rV); do
    [ "v$t" = "$cur" ] && continue
    [ -f "$versions/v$t/failed" ] && continue
    if [ -z "$cur" ] || newer "$cur" "v$t"; then
      echo "v$t"
      return
    fi
  done
}

# Completed versions, without the v, one per line.
kept_tags() {
  local d
  [ -d "$versions" ] || return 0
  for d in "$versions"/v*; do
    [ -f "$d/.complete" ] && basename "$d" | sed 's/^v//'
  done
  return 0
}

latest_release() {
  local tok json tag
  tok="$(token)"
  local args=(-fsSL --max-time 30 -H "Accept: application/vnd.github+json")
  [ -n "$tok" ] && args+=(-H "Authorization: Bearer $tok")
  if json="$(curl "${args[@]}" "$api" 2>/dev/null)"; then
    tag="$(jq -r 'select((.draft // false) == false and (.prerelease // false) == false) | .tag_name // empty' <<<"$json")"
    [ -n "$tag" ] || die "the latest release has no tag (or is a draft or pre-release): $api"
  else
    log warn "GitHub's API did not answer ($api; rate-limited?); asking $web"
    local loc
    loc="$(curl -fsSL --max-time 30 -o /dev/null -w '%{url_effective}' "$web" 2>/dev/null)" ||
      die "could not ask GitHub for the latest release ($api, $web)"
    tag="${loc##*/tag/}"
    [ "$tag" != "$loc" ] || die "github.com did not name the latest release ($web led to $loc)"
  fi
  valid_tag "$tag" || die "the latest release's tag is not vYY.M.MICRO: $tag"
  echo "$tag"
}

# The flake ref of TAG's source.
source_ref() {
  if [ -n "$flake" ]; then
    echo "$flake/$1"
  else
    echo "tarball+https://github.com/$repo/archive/refs/tags/$1.tar.gz"
  fi
}

# The binary cache's packages for TAG into DIR, as GC roots. Never builds.
fetch_nix() {
  local tag="$1" dir="$2" p tok
  local ref
  ref="$(source_ref "$tag")"
  local refs=()
  for p in $packages; do refs+=("$ref#$p"); done
  tok="$(token)"
  local out
  # --max-jobs 0: nothing is built here; a package the cache lacks fails.
  if ! out="$(NIX_CONFIG="${NIX_CONFIG:-}${tok:+
access-tokens = github.com=$tok}" "$nix_cmd" build --no-link --print-out-paths \
    --max-jobs 0 --option builders "" --option fallback false "${refs[@]}" 2>"$dir/.nix-build.log")"; then
    log warn "$tag: not in the binary cache for this system: $(tail -1 "$dir/.nix-build.log")"
    return 1
  fi
  local paths=()
  mapfile -t paths <<<"$out"
  local i=0
  for p in $packages; do
    [ -n "${paths[$i]:-}" ] || {
      log error "$tag: nix build gave no path for $p"
      return 1
    }
    "$nix_store_cmd" --add-root "$dir/$p" --realise "${paths[$i]}" >/dev/null
    i=$((i + 1))
  done
  rm -f "$dir/.nix-build.log"
}

sha256() {
  if command -v sha256sum >/dev/null; then
    sha256sum "$1" | awk '{print $1}'
  else
    shasum -a 256 "$1" | awk '{print $1}'
  fi
}

# expected SUMS FILE: FILE's SHA-256 in SHA256SUMS.
expected() { grep -E "[ /*]$2\$" "$1" | awk '{print $1}' | head -1; }

# download URL FILE SUMS NAME: FILE from URL, checked against SUMS.
download() {
  local want got
  curl -fsSL --max-time 600 -o "$2" "$1" || {
    log error "could not download $1"
    return 1
  }
  want="$(expected "$3" "$4")"
  [ "${#want}" -eq 64 ] || {
    log error "no SHA-256 for $4 in SHA256SUMS"
    return 1
  }
  got="$(sha256 "$2")"
  [ "$want" = "$got" ] || {
    log error "$4: SHA-256 $got, SHA256SUMS says $want"
    return 1
  }
}

# The release's own tarball (macOS until its Nix packages are in the cache).
fetch_tarball() {
  local tag="$1" dir="$2" v="${1#v}"
  [ -n "$target" ] || {
    log error "no release target for this system (DRIVE_UPDATE_TARGET)"
    return 1
  }
  local tmp name
  tmp="$(mktemp -d)"
  name="drive-$v-$target"
  curl -fsSL --max-time 60 -o "$tmp/SHA256SUMS" "$download/$tag/SHA256SUMS" || {
    log error "$tag: could not download SHA256SUMS"
    rm -rf "$tmp"
    return 1
  }
  download "$download/$tag/$name.tar.gz" "$tmp/$name.tar.gz" "$tmp/SHA256SUMS" "$name.tar.gz" || {
    rm -rf "$tmp"
    return 1
  }
  mkdir -p "$dir/release/bin"
  tar -xzf "$tmp/$name.tar.gz" -C "$tmp"
  install -m755 "$tmp/$name/drive" "$tmp/$name/drive-node" "$dir/release/bin/"
  ln -s drive "$dir/release/bin/drive-agent"
  local p
  for p in $packages; do
    case "$p" in
    drive | drive-node) ln -sfn release "$dir/$p" ;;
    esac
  done
  if [ "$app" = 1 ]; then
    local zip="Drive-$v-$target.zip"
    download "$download/$tag/$zip" "$tmp/$zip" "$tmp/SHA256SUMS" "$zip" || {
      rm -rf "$tmp"
      return 1
    }
    mkdir -p "$dir/app"
    (cd "$dir/app" && unzip -q "$tmp/$zip")
    [ -d "$dir/app/Drive.app" ] || {
      log error "$zip has no Drive.app"
      rm -rf "$tmp"
      return 1
    }
  fi
  rm -rf "$tmp"
  log "$tag: from the release tarball $name.tar.gz (SHA-256 checked against SHA256SUMS)"
}

# Run the new binaries the way nothing live is touched: never the desktop app.
smoke() {
  local tag="$1" dir="$2" p tmp rc
  tmp="$(mktemp -d)"
  for p in $packages; do
    case "$p" in
    drive)
      DRIVE_AGENT_DIR="$tmp" timeout 20 "$dir/drive/bin/drive" help >"$tmp/out" 2>&1 || {
        log error "$tag: \`drive help\` failed: $(tail -1 "$tmp/out")"
        rm -rf "$tmp"
        return 1
      }
      [ -s "$tmp/out" ] || {
        log error "$tag: \`drive help\` printed nothing"
        rm -rf "$tmp"
        return 1
      }
      ;;
    drive-node)
      # It has no --version: a flag it refuses (exit 2) proves it loads and
      # runs, and it opens no data, listens on nothing.
      rc=0
      timeout 20 "$dir/drive-node/bin/drive-node" --drive-update-smoke-test x >"$tmp/out" 2>&1 || rc=$?
      [ "$rc" -eq 2 ] || {
        log error "$tag: drive-node did not start (exit $rc): $(tail -1 "$tmp/out")"
        rm -rf "$tmp"
        return 1
      }
      ;;
    drive-desktop)
      [ -x "$dir/drive-desktop/bin/drive-app" ] || {
        log error "$tag: no bin/drive-app in drive-desktop"
        rm -rf "$tmp"
        return 1
      }
      ;;
    esac
  done
  rm -rf "$tmp"
}

stage() {
  local tag="$1" dir="$versions/$1"
  [ -f "$dir/.complete" ] && return 0
  rm -rf "$dir"
  mkdir -p "$dir"
  log "$tag: fetching ${packages// /, } from the binary cache"
  if ! fetch_nix "$tag" "$dir"; then
    if [ "$tarball" = auto ]; then
      rm -rf "$dir" && mkdir -p "$dir"
      fetch_tarball "$tag" "$dir" || {
        rm -rf "$dir"
        die "$tag: could not be fetched; staying on $(current_tag || true)"
      }
    else
      rm -rf "$dir"
      die "$tag: could not be fetched (nothing is compiled here); staying where it is"
    fi
  fi
  smoke "$tag" "$dir" || {
    rm -rf "$dir"
    die "$tag: smoke test failed; staying where it is"
  }
  touch "$dir/.complete"
  log "$tag: staged and smoke-tested"
}

in_window() {
  local now="${DRIVE_UPDATE_NOW:-$(date +%H:%M)}" from="${window%-*}" to="${window#*-}"
  if [[ "$from" < "$to" || "$from" = "$to" ]]; then
    [[ ! "$now" < "$from" && "$now" < "$to" ]]
  else
    [[ ! "$now" < "$from" || "$now" < "$to" ]]
  fi
}

# --- the services -----------------------------------------------------------

uid() { id -u; }

domain() {
  case "$manager" in
  launchd-gui) echo "gui/$(uid)" ;;
  launchd-system) echo system ;;
  esac
}

svc_active() {
  case "$manager" in
  systemd-user) "$systemctl_cmd" --user is-active --quiet "$1" ;;
  launchd-*) "$launchctl_cmd" print "$(domain)/$1" 2>/dev/null | grep -q 'state = running' ;;
  esac
}

svc_restarts() {
  case "$manager" in
  systemd-user) "$systemctl_cmd" --user show -p NRestarts --value "$1" 2>/dev/null || echo 0 ;;
  launchd-*) "$launchctl_cmd" print "$(domain)/$1" 2>/dev/null | sed -n 's/.*\bpid = \([0-9]*\).*/\1/p' | head -1 ;;
  esac
}

svc_restart() {
  case "$manager" in
  systemd-user) "$systemctl_cmd" --user restart "$1" ;;
  launchd-*) "$launchctl_cmd" kickstart -k "$(domain)/$1" ;;
  esac
}

# The drive binary the services run now.
drive_bin() {
  if [ -x "$current/drive/bin/drive" ]; then
    echo "$current/drive/bin/drive"
  else
    echo "$(path_of "" drive)/bin/drive"
  fi
}

# probe KIND: the service answers, not just runs. KIND may name several,
# joined by + (server+mount: one process that is both, drive#215).
probe() {
  case "$1" in
  *+*)
    local k
    for k in ${1//+/ }; do probe "$k" || return 1; done
    ;;
  server)
    [ -z "$server_url" ] && return 0
    [ "$(curl -fsS --max-time 5 "$server_url/health" 2>/dev/null)" = ok ]
    ;;
  mount)
    local args=()
    [ -n "$agent_dir" ] && args=(--dir "$agent_dir")
    timeout 15 "$(drive_bin)" "${args[@]}" status >/dev/null 2>&1
    ;;
  *) return 0 ;;
  esac
}

# healthy KIND UNIT: running and answering within the timeout, and still the
# same process a few seconds later (not crash-looping).
healthy() {
  local kind="$1" unit="$2" waited=0 before
  while :; do
    if svc_active "$unit" && probe "$kind"; then break; fi
    waited=$((waited + 1))
    [ "$waited" -ge "$health_timeout" ] && return 1
    sleep 1
  done
  before="$(svc_restarts "$unit")"
  sleep "$settle"
  svc_active "$unit" && [ "$(svc_restarts "$unit")" = "$before" ] && probe "$kind"
}

# The units that run now, in restart order (stopped ones stay stopped).
running_units() {
  local u
  for u in $units; do
    if svc_active "${u#*=}"; then echo "$u"; else log "${u#*=}: not running; not restarted"; fi
  done
}

# restart_all: restart and check each running unit; the first failure's why.
restart_all() {
  local u kind unit
  for u in $1; do
    kind="${u%%=*}" unit="${u#*=}"
    svc_restart "$unit" || {
      echo "$unit did not restart"
      return 1
    }
    if healthy "$kind" "$unit"; then
      log "$unit: healthy"
    elif ! svc_active "$unit"; then
      echo "$unit is not running"
      return 1
    else
      case "$kind" in
      server) echo "$unit is not answering at $server_url/health" ;;
      mount) echo "$unit's agent is not answering (drive status)" ;;
      *+*)
        if ! probe server; then
          echo "$unit is not answering at $server_url/health"
        else
          echo "$unit's agent is not answering (drive status)"
        fi
        ;;
      *) echo "$unit is not running" ;;
      esac
      return 1
    fi
  done
}

# point TAG: current -> versions/TAG (or, empty, the Nix config's pin), atomically.
point() {
  if [ -z "$1" ]; then
    rm -f "$current"
  else
    ln -s "versions/$1" "$current.new.$$"
    mv -T "$current.new.$$" "$current"
  fi
}

# The store path a version would run for PACKAGE (empty: the pinned one).
path_of() {
  if [ -n "$1" ]; then
    readlink -f "$versions/$1/$2" 2>/dev/null || true
  else
    local w
    for w in $pinned; do
      [ "${w%%=*}" = "$2" ] && echo "${w#*=}" && return
    done
  fi
}

same_build() {
  local p
  for p in $packages; do
    [ "$(path_of "$1" "$p")" = "$(path_of "$2" "$p")" ] || return 1
  done
}

install_app() {
  local tag="$1" src="$versions/$1/app/Drive.app" dest="$app_dest/Drive.app"
  [ "$app" = 1 ] && [ -d "$src" ] || return 0
  rm -rf "$dest.new"
  ditto "$src" "$dest.new" 2>/dev/null || cp -R "$src" "$dest.new"
  chmod -R u+w "$dest.new"
  if [ -e "$dest" ]; then mv "$dest" "$dest.old"; fi
  mv "$dest.new" "$dest"
  rm -rf "$dest.old"
  log "$tag: Drive.app installed in $app_dest (it runs the new version from its next start)"
}

apply() {
  local tag="$1" prev
  prev="$(current_tag)"
  [ "$prev" = "$tag" ] && {
    log "already at $tag"
    return 0
  }
  local run
  run="$(running_units)"
  point "$tag"
  if same_build "$tag" "$prev"; then
    log "$tag: same build as ${prev:-the pinned package}; now at $tag, nothing to restart"
    prune
    return 0
  fi
  log "$tag: switching from ${prev:-the pinned package}; restarting $(echo "$run" | sed 's/^[a-z]*=//' | tr '\n' ' ')"
  local why
  if why="$(restart_all "$run")"; then
    install_app "$tag"
    log "now at $tag (was ${prev:-the pinned package})"
    prune
    return 0
  fi
  log error "$tag failed its health check: $why; rolling back to ${prev:-the pinned package}"
  printf '%s\t%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "$why" >"$versions/$tag/failed"
  point "$prev"
  if why="$(restart_all "$run")"; then
    log "rolled back to ${prev:-the pinned package}; healthy"
  else
    log error "rolled back to ${prev:-the pinned package}, but it is not healthy either: $why"
  fi
  prune
  return 1
}

# Keep the current version and KEEP others (newest first); drop the rest's roots.
prune() {
  local cur n=0 t
  cur="$(current_tag)"
  for t in $(kept_tags | sort -rV); do
    [ "v$t" = "$cur" ] && continue
    if [ -f "$versions/v$t/failed" ]; then
      # Its roots go; the marker stays, so it is not tried again (and a
      # forget-failed fetches it afresh).
      find "$versions/v$t" -mindepth 1 -maxdepth 1 ! -name failed -exec rm -rf {} +
      continue
    fi
    n=$((n + 1))
    if [ "$n" -gt "$keep" ]; then
      rm -rf "${versions:?}/v$t"
      log "v$t: dropped (keeping $keep previous versions)"
    fi
  done
}

# --- the lock ---------------------------------------------------------------

lock() {
  mkdir -p "$state"
  local l="$state/.lock"
  if ! mkdir "$l" 2>/dev/null; then
    local pid
    pid="$(cat "$l/pid" 2>/dev/null || true)"
    if [ -n "$pid" ] && kill -0 "$pid" 2>/dev/null; then
      log "another drive-update (pid $pid) is running"
      exit 0
    fi
    rm -rf "$l"
    mkdir "$l"
  fi
  echo $$ >"$l/pid"
  trap 'rm -rf "$state/.lock"' EXIT
}

# --- commands ---------------------------------------------------------------

cmd_check() {
  local want cur
  cur="$(current_tag)"
  if [ -n "$pin" ]; then
    valid_tag "$pin" || die "the pinned version is not vYY.M.MICRO: $pin"
    want="$pin"
    [ "$cur" = "$want" ] && {
      log "pinned to $want; it runs"
      return 0
    }
  else
    want="$(latest_release)"
    if [ "$cur" = "$want" ]; then
      log "up to date at $want"
      return 0
    fi
    if ! newer "$want" "$cur"; then
      log "the latest release, $want, is older than $cur; keeping $cur"
      return 0
    fi
    if [ -f "$versions/$want/failed" ]; then
      log warn "$want failed its health check ($(cut -f2 "$versions/$want/failed")); not tried again (drive-update forget-failed $want)"
      return 0
    fi
  fi
  log "$want is available (running ${cur:-the pinned package})"
  stage "$want"
  case "$policy" in
  manual)
    log "$want is staged; \`drive-update apply\` switches to it"
    return 0
    ;;
  window)
    if ! in_window; then
      log "$want is staged; it is applied in the window $window"
      return 0
    fi
    ;;
  esac
  apply "$want"
}

cmd_apply() {
  local t best=""
  if [ -n "$pin" ]; then
    best="$pin"
    stage "$best"
  else
    for t in $(kept_tags | sort -V); do
      [ -f "$versions/v$t/failed" ] || best="v$t"
    done
  fi
  [ -n "$best" ] || die "nothing is staged (drive-update check fetches the latest release)"
  apply "$best"
}

cmd_rollback() {
  local cur prev
  cur="$(current_tag)"
  [ -n "$cur" ] || die "running the pinned package; there is nothing to roll back to"
  prev="$(previous_tag "$cur")"
  log "rolling back from $cur to ${prev:-the pinned package}"
  # Not tried again by the timer until forgotten.
  printf '%s\t%s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)" "rolled back by hand" >"$versions/$cur/failed"
  local run why
  run="$(running_units)"
  point "$prev"
  if why="$(restart_all "$run")"; then
    log "now at ${prev:-the pinned package}"
  else
    die "rolled back to ${prev:-the pinned package}, but it is not healthy: $why"
  fi
}

cmd_status() {
  local cur t
  cur="$(current_tag)"
  echo "running:  ${cur:-the pinned package}"
  [ -n "$pin" ] && echo "pinned:   $pin"
  echo "policy:   $policy$([ "$policy" = window ] && echo " ($window)")"
  local d
  for d in $( (ls -d "$versions"/v* 2>/dev/null || true) | sort -rV); do
    t="$(basename "$d")"
    if [ -f "$d/failed" ]; then
      echo "$t  failed $(cut -f1 "$d/failed"): $(cut -f2- "$d/failed")"
    elif [ -f "$d/.complete" ]; then
      echo "$t$([ "$t" = "$cur" ] && echo "  (current)")"
    fi
  done
}

main() {
  local cmd="${1:-check}"
  case "$cmd" in
  check) lock && cmd_check ;;
  apply) lock && cmd_apply ;;
  rollback) lock && cmd_rollback ;;
  forget-failed)
    valid_tag "${2:-}" || die "forget-failed vYY.M.MICRO"
    rm -f "$versions/$2/failed"
    log "$2 will be tried again"
    ;;
  status) cmd_status ;;
  -h | --help | help)
    cat <<'USAGE'
drive-update [check]          stage the latest release (or the pinned one); apply it when the policy allows
drive-update apply            apply the staged release now
drive-update rollback         go back to the previous version
drive-update forget-failed V  try V again although its health check failed
drive-update status           what runs, what is staged, what is kept
USAGE
    ;;
  *) die "unknown command $cmd (check, apply, rollback, forget-failed, status)" ;;
  esac
}

main "$@"
