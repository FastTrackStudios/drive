# Releases

Drive releases are CalVer tags, `vYY.M.MICRO` (`v26.11.0`, `v26.11.1`,
`v26.12.0`), on a commit of `main`. **The tag is the release:** there are
no release branches, PRs or commits, and the version in `Cargo.toml` stays
`0.1.0` on `main`. The release build writes the tag's version into its own
checkout.

**Nothing runs CI automatically.** Pushes and pull requests start no
workflow: the checks are local while developing. The release workflow,
[`.github/workflows/release.yml`](../.github/workflows/release.yml), runs
when a tag is pushed or when someone asks for it. The one other,
[`drive-ios.yml`](../.github/workflows/drive-ios.yml), is Drive on the
iPhone ([below](#the-iphone-app)); a push to its branch only builds it.

## Cutting a release

```sh
just release-plan            # the latest tag, the next version, the notes so far
just release --dry-run       # what it would tag, without tagging
just release                 # tag origin/main as the next version and push: this ships
just release <sha>           # a given commit of main instead
just release-notes v26.11.0  # a tag's notes
```

`just release` refuses these:
- A commit not on `origin/main`.
- A commit that is already released.
- A commit older than the latest release.
- A commit the iPhone app does not compile from. Only a Mac with Xcode can
  say: run it on one, or set `DRIVE_MAC=user@host:/folder` to have one asked
  over ssh (the folder keeps the build for the next time). `just ci-ios [sha]`
  is this check alone; `just release --no-ios` leaves it out, when no Mac can
  be reached.

The next version is the current month's next `MICRO`: `MICRO` counts up
within a month and restarts at `0` in a new one. The release notes come
from `main`'s first-parent commit titles since the previous tag (one
conventional commit per PR), grouped into Features, Fixes, Performance and
Other.

## What the tag runs

1. **Checks**, in parallel on THEBATTLESHIP's `thebattleship` runners: the
   tests (`just ci-tests`), rustfmt, clippy and the release script's
   self-test (`just ci-lint`), and the browser build (`just ci-wasm`).
   Clippy runs with `-D warnings` (natively and for the browser build) and
   rustfmt with `--check`, so any warning or unformatted code fails the
   checks.
2. **Binaries**, only if every check passed. Each build stamps the tag's
   version into its checkout, checks that the tag is on `main` and matches,
   and runs `scripts/dist.sh`:
   - `x86_64-unknown-linux-gnu` on a `thebattleship-release` runner;
   - `aarch64-apple-darwin` and `x86_64-apple-darwin` on airlock (`airlock`
     runner), with the agent built without the FUSE mount.
3. **Nix packages**, built from `github:FastTrackStudios/drive/<tag>`
   exactly as a machine evaluates them, unstamped, and pushed to
   `fasttrackstudio.cachix.org`. For x86_64-linux they are built on
   THEBATTLESHIP (`#drive`, `#drive-node`, `#drive-desktop`). Linux only
   for now: building aarch64-darwin on airlock filled its internal disk (its
   Nix store) on 2026-11-30, crashing its runner. The Macs use the
   release's macOS tarball, checked against `SHA256SUMS`.
4. **GitHub Release**: the tag's notes, every tarball, and one `SHA256SUMS`.

Machines run the release from Nix through `services.drive`
([nix.md](nix.md)). Its drive-update follows the latest published Release:
within 15 minutes of the Release, every machine fetches it from the cache,
switches, checks it is healthy, and rolls back if not, with no flake update.
Development builds stay in dev checkouts.

If any check fails, the tag gets no Release. Fix forward on `main` and
release the next version. A tag is never moved, deleted or reused.

## Why it is fast

Every THEBATTLESHIP runner has kache as its `RUSTC_WRAPPER`. The jobs build
inside the repo's dev shell (`devenv shell`), whose `rustc` is the same Nix
store path as a local `devenv shell` on this machine. So kache serves every
crate already compiled here, by a local build or an earlier run, and a
release mostly compiles nothing.

The checks build the tag's commit **unstamped**, exactly as a local build
of that commit, so they hit the cache too. Keep that true:
- Keep rustflags in `.cargo/config.toml`. A `RUSTFLAGS` in the workflow
  changes every crate's cache key.
- Move the toolchain pins only with devenv-fleet.

Each build kind (tests, lint, wasm, dist) keeps its own target dir under
the repo's `$CI_CACHE_DIR` on the runner.

## Checks without a release

```sh
just ci                     # locally: everything the tag runs first
just ci-remote my-branch    # the same on THEBATTLESHIP, for a pushed branch; publishes nothing
```

The runners' job gate (`~/.flake/hosts/THEBATTLESHIP/github-runners.nix`)
accepts only these for this public repo:
- a `v*` tag push;
- a push to `main` or `release/v*` (this workflow has no push trigger, so
  only tags start it);
- a `workflow_dispatch`, which needs write access.

It refuses everything else, forks included.

## The iPhone app

Drive's iPhone app is `apps/drive` built with the `mobile` feature: the same
app in a web view (`dx bundle --platform ios`, [`scripts/bundle/ios.sh`](../scripts/bundle/ios.sh);
`just bundle-ios sim` on a Mac). A phone runs no node and no agent, so the app
reaches the hosted node (`wss://drive.fasttrackstudio.app/sync`, unless
`DRIVE_NODE` or an agent's config names another) and signs in with the issuer
in the system's sign-in sheet, back on `app.fasttrackstudio.drive://auth/callback`
(client `drive`; the redirect is in infra's `auth-oidc-clients.json`). Files
open in the system's Quick Look and share sheet, and a file opened once is kept
on the phone (by its content hash) and opens again offline.

[`drive-ios.yml`](../.github/workflows/drive-ios.yml) builds and signs it on
airlock (the `task-release-mac` pool: the signing keychain and the App Store
Connect key are on that Mac, never in GitHub):

- a **push to `ios-testflight`** builds and signs, and uploads nothing;
- **Run workflow** with `upload` on builds, signs and uploads to TestFlight from
  the branch chosen, with no release tag (the marketing version is the latest
  release's, the build number unix seconds);
- a **release tag** (`v*.*.*`) does nothing here, unless the repository variable
  `DRIVE_IOS_ON_TAG` is `true` (it is off): then it stamps the tag's version,
  builds, signs and uploads, and adds a line to the Release's notes. It is a
  separate run from the release's own jobs: a failure here does not stop a
  release.

What to Test, and whether a build has reached the internal testers:
`ruby scripts/apple/what-to-test.rb app.fasttrackstudio.drive BUILD notes.txt`
(on that Mac, with `~/.appstoreconnect/config.env` exported).

The upload needs an **App Store Connect app record** for
`app.fasttrackstudio.drive`, which the API cannot create: App Store Connect,
Apps, +, New App (iOS, name Drive, that bundle id, a SKU). The workflow looks
for it first and stops, with these steps in its summary, when an upload is asked
for and there is none. Its provisioning profiles are named `Drive App Store`
(upload) and `Drive App Store Build` (build only), never one Task or Studio
signs with.
