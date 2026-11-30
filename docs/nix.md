# Drive from Nix, kept on the latest release

Drive is one install on every machine: its background process is the
server for that machine, and a machine that also serves the web client (the
VPS) turns that on. This flake has modules that install it, configure it,
and keep it on the latest **published** release without a flake update:

- `homeManagerModules.default`: systemd user units on Linux, launchd
  agents on macOS.
- `darwinModules.default` (nix-darwin): the Macs' setup. LaunchDaemons run
  as the user from boot, and Drive.app is installed in `/Applications`.

Both use `services.drive`. Nix still decides what runs and how: which
services, their flags, the restart policy, a pin. The release decides
which version runs.

## One process (drive#215)

A machine runs **one** background process, the `drive` unit: `drive mount
<path>` (or `drive serve` without a mount, and always on macOS), with the
server (what `drive-node` was) inside it when `server.enable` is on. It
listens where drive-node listened (`server.listen`, `127.0.0.1:8096`), so
other machines, the web app and the desktop app reach it unchanged. Off,
the process runs with `--no-server` and uses the server its config names
(today's laptops and Macs, on `drive.fasttrackstudio.app`). A machine that
is only a server (the VPS, no `drive init`) runs `drive serve --server`.

| | `layout = "one"` (default) | `layout = "split"` (deprecated) |
|---|---|---|
| Linux units | `drive` | `drive-server` (drive-node) and `drive-mount` |
| macOS (launchd) | `app.fasttrackstudio.drive` | the same, and `app.fasttrackstudio.drive.server` |
| The server's settings | `--server --server-listen … --server-data … --server-org … --server-issuer … --server-app PREFIX=DIR` | `drive-node --listen … --data …` |
| drive-update restarts | `drive` (checked at `/health` and with `drive status`), then the desktop | the server, the mount, the desktop |

`server.extraArgs` are drive-node's flags either way: in the one process
each `--flag` is passed as `--server-flag`. The one unit takes
`server.workingDirectory` (relative `dataDir` and web app folders resolve
from it, as before) and both `server.environment` and `mount.environment`.

One process means one stop: the mount comes down first (within its 15 s
deadline, drive#216), then the server, which saves every changed document
before the process ends.

`layout = "split"` keeps the two units for one release, so a machine can be
cut over when it suits; it prints a deprecation warning. The launcher never
runs the one unit on a release from before drive#215 (it would run without
a server): it falls back to the pinned package and says so in the log.

### Cutting a machine over

1. Let drive-update install a release with drive#215 first (`drive-update
   status`). Until then, set `layout = "split"` if the flake input moves.
2. Switch with the default layout. home-manager stops `drive-server` and
   `drive-mount` and starts `drive`: the same data folder, the same
   address, the same mount.
3. Check: `systemctl --user status drive`, `curl http://127.0.0.1:8096/health`,
   `drive status`. Back: `layout = "split"` and switch again.

## A workstation (Linux)

```nix
{
  inputs.drive.url = "github:FastTrackStudios/drive";
  # in home-manager:
  imports = [ inputs.drive.homeManagerModules.default ];

  services.drive = {
    enable = true;
    mount.enable = true;          # drive mount ~/Drive --no-server  (unit drive)
    desktop.enable = true;        # drive-app --background in the tray (drive-desktop)
    # autoUpdate is on by default: every 15 min, switch at once.
  };
}
```

THEBATTLESHIP, which also runs the production server and its web apps:

```nix
services.drive = {
  enable = true;
  mount.enable = true;
  mount.environment.OTEL_EXPORTER_OTLP_ENDPOINT = "http://127.0.0.1:4318";
  desktop.enable = true;
  server = {
    enable = true;                # the server in the same process (unit drive)
    listen = "127.0.0.1:8096";
    workingDirectory = "/run/media/Development/fasttrackstudio/drive";
    dataDir = "data";
    org = "codywright";
    issuer = "https://auth.fasttrackstudio.app";
    environment.OTEL_EXPORTER_OTLP_ENDPOINT = "http://127.0.0.1:4318";
  };
  web = {
    enable = true;
    apps = {
      "/" = "target/dx/drive-app/release/web/public";
      "/studio" = "/run/media/Development/fasttrackstudio/studio/target/dx/studio-app/debug/web/public";
    };
  };
};
```

## The VPS (server and web client)

```nix
services.drive = {
  enable = true;
  server = {
    enable = true;
    org = "codywright";
    issuer = "https://auth.fasttrackstudio.app";
  };
  web.enable = true;
  web.apps."/" = "/srv/drive-web/drive-app";
  # Restart only at night:
  autoUpdate.restart = "window";
  autoUpdate.window = "04:00-05:00";
};
```

`mount.enable` with `mount.path = null` runs the background process
without a mount (`drive serve`). The VPS has no device set up (no `drive
init`), so its one unit, `drive serve --server …`, runs only the server.

## A small device (search from a peer)

Every Drive keeps every location's index and answers searches itself,
offline too ([files.md](files.md), Search). A machine short of disk can
keep none:

```nix
services.drive.search.catalog = "peer";
```

It then downloads no other machine's index and asks the server it is set
up with to search (`drive … --search-catalog peer`, the config's
`search.catalog`). Its own locations are still indexed and published.
Asking any peer, not only that server, waits on the registry going peer
to peer (drive#215, phase 3).

## A Mac (nix-darwin)

```nix
imports = [ inputs.drive.darwinModules.default ];
services.drive = {
  enable = true;
  user = "rat";                   # the daemons run as this account
  mount.enable = true;            # drive serve (Finder's Drive is the File Provider)
  desktop.enable = true;          # Drive.app in /Applications and the menu bar
  appPackage = pkgs.drive-app-release;   # the first Drive.app, before any update
  # Until the release's macOS packages are in the binary cache (see below),
  # pin the fallback to the release tarball so a switch compiles nothing:
  package = pkgs.drive-release;
  serverPackage = pkgs.drive-release;
};
```

The daemon keeps the label `app.fasttrackstudio.drive` it has had since
2026-11-24. drive-update runs as a root LaunchDaemon, so it can restart the
daemons and replace `/Applications/Drive.app`. Once it has installed a
release, a switch no longer copies `appPackage` over a newer Drive.app.

## The options

| Option | Default | |
|---|---|---|
| `enable` | false | |
| `package`, `serverPackage`, `desktopPackage` | this flake's | The fallback: what runs before the first update, or with updating off |
| `version` | null | null follows the latest release. A tag (`"v26.11.15"`) runs that release, older or newer, and never moves from it |
| `layout` | `"one"` | `"split"`: drive-server and drive-mount, deprecated (above) |
| `relays` | `[ "https://relay.fasttrackstudio.app" "n0" ]` | iroh relays for file transfers, in order (`n0`: n0's public ones): the server's `--relay` (`--server-relay` in the one process), the background process's `DRIVE_RELAY` (over its config's `relay`). A list replaces the default ([transfer.md](transfer.md#relays)) |
| `mount.{enable,path,dir,environment}` | off, `~/Drive`, agent default | |
| `server.{enable,listen,dataDir,workingDirectory,org,issuer,extraArgs,environment}` | off, `127.0.0.1:8096`, `~/.local/share/drive-node` | the server's settings (`--server-*` in the one process, `drive-node`'s flags in split) |
| `web.{enable,apps}` | off, `{}` | prefix → folder, `--app PREFIX=DIR` |
| `search.catalog` | `"full"` | `"peer"`: keep no other machine's index and ask a peer to search (`--search-catalog peer`; below) |
| `desktop.enable` | off | |
| `autoUpdate.enable` | true | |
| `autoUpdate.interval` | `"15min"` | |
| `autoUpdate.restart` | `"immediate"` | `immediate`, `window` (stage now, switch inside `window`), `manual` (`drive-update apply`) |
| `autoUpdate.window` | `"03:00-05:00"` | local time, may wrap midnight |
| `autoUpdate.keep` | 2 | previous versions kept for rollback |
| `autoUpdate.tokenFile` | null | a GitHub token for the API. Optional: without one, a rate-limited API falls back to github.com's own redirect, and sources come from the tag's tarball |
| `autoUpdate.tarballFallback` | macOS only | use the release tarball when the cache lacks a package |
| `stateDir` | `~/.local/state/drive` (darwin: `/Library/Application Support/Drive/updates`) | |

## What drive-update does

Each run (`drive-update.timer`, or launchd's `StartInterval`):

1. It asks GitHub for the latest published release
   (`/repos/FastTrackStudios/drive/releases/latest`). The release workflow
   publishes a release only after every job passes, so a pushed tag is not
   enough. With `version` set, it uses that tag instead.
2. If that release is newer than what runs, it realises
   `github:FastTrackStudios/drive/<tag>#drive` (and `#drive-node` and
   `#drive-desktop`, as enabled) with `--max-jobs 0`, from the binary
   cache only, so it never compiles. GC roots go in `versions/<tag>/`.
   On macOS without a cached package, it downloads the release tarball
   (and Drive.app's zip) and checks them against `SHA256SUMS`.
3. It runs a smoke test that touches nothing live: `drive help`, then
   `drive-node` with a flag it refuses (exit 2: the binary loads and runs).
   The desktop app is never launched; the test only checks that it is
   there.
4. `restart`: `immediate` switches now. `window` and `manual` stop here,
   with the release staged.
5. It switches `current -> versions/<tag>` (atomically), then restarts the
   running units in order: `drive` (split: the server, then the mount),
   then the desktop. Units that were stopped stay stopped. Each restarted
   unit must be active, and must still be the same process a few seconds
   later. The server must answer `GET /health` and the background process
   must answer `drive status` (its app socket); the one `drive` unit, when
   it is both, must answer both (`server+mount=drive.service` in
   `DRIVE_UPDATE_UNITS`).
6. If a check fails, it switches `current` back, restarts the units again,
   and marks the release `failed`, so the timer does not try it again.
   Otherwise it keeps `keep` previous versions and drops older GC roots.

The services start through a small launcher. It runs
`<stateDir>/current/<package>/bin/...` when drive-update has installed a
version, else the pinned package. The `drive` on PATH works the same way.
If drive-update finds that a release is the same build as what runs, it
switches without restarting.

### The log

One line per step. Read it with `journalctl --user -u drive-update`; on
macOS, `~/Library/Logs/drive-update.log` (home-manager) or
`/var/log/drive-update.log` (nix-darwin):

```
drive-update: up to date at v26.11.15
drive-update: v26.11.16 is available (running v26.11.15)
drive-update: v26.11.16: fetching drive, drive-desktop, drive-node from the binary cache
drive-update: v26.11.16: staged and smoke-tested
drive-update: v26.11.16: switching from v26.11.15; restarting drive.service drive-desktop.service
drive-update: drive.service: healthy
drive-update: drive-desktop.service: healthy
drive-update: now at v26.11.16 (was v26.11.15)
```

A failure:

```
drive-update: v26.11.17 failed its health check: drive.service is not answering at http://127.0.0.1:8096/health; rolling back to v26.11.16
drive-update: rolled back to v26.11.16; healthy
drive-update: v26.11.17 failed its health check (...); not tried again (drive-update forget-failed v26.11.17)
```

## Pin, roll back, apply by hand

```sh
drive-update status                 # what runs, what is staged or kept, what failed
drive-update rollback               # back to the previous kept version (and don't retry this one)
drive-update forget-failed v26.11.17
drive-update apply                  # switch to the staged release now (restart = manual or window)
systemctl --user start drive-update # check now
```

To pin, set `services.drive.version = "v26.11.15";` and switch. The next
run installs that tag and stays on it. To go back to following releases,
set `version = null`. With `autoUpdate.enable = false` and no `version`,
there is no updater, and the services run the packages the Nix config pins,
as before.

## Tests

`nix flake check` runs:
- `checks.<system>.drive-update`: shellcheck, then
  [`nix/tests/drive-update-test.sh`](../nix/tests/drive-update-test.sh),
  which runs the updater against a fake GitHub (file:// URLs), a fake Nix
  and a fake systemctl. It covers staging, the restart order, rollback
  after a failed health check, the one process checked as both server and
  agent, uncached releases, smoke failures, the window, manual apply,
  pruning, pins, the tarball checksum, and a bad tag.
- `checks.x86_64-linux.modules`: both modules evaluated for Linux and
  macOS, with home-manager's and nix-darwin's options stubbed. The units
  they write are checked against today's setups, in the one-process layout
  (THEBATTLESHIP, the VPS, a laptop, the Macs) and the split one.
