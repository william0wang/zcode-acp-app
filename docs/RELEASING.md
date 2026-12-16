# Releasing

A release publishes exactly one artifact: the signed Android APK, built on
the maintainer's machine and attached to a GitHub Release. The desktop
workbench is a local build with no artifact channel, and the web SPA
is never deployed by this project — there is no hosted instance and no CI
deploy; anyone who wants the web build hosts it themselves (see the README).

## Desktop workbench

No release pipeline. `scripts/build-macos-gpui.sh` builds
`dist/ZCode-acp.app`, `scripts/build-linux-gpui.sh` builds `dist/ZCode-acp`
and `scripts/build-windows-gpui.ps1` builds `dist\ZCode-acp.exe`, all from the
version in `src-gpui/Cargo.toml` (`[workspace.package].version`), which
follows the repo's main version — bump it in the same commit as the other
carriers when cutting a release so the two lines never report different
numbers. There is no tag and no upload. Signing is opt-in and local — a
gitignored `.signing/macos.properties` naming a code-signing identity in the
maintainer's keychain, so macOS permission grants survive rebuilds (see the
README) — and either way the bundle runs on the build machine and needs a
one-time right-click → Open elsewhere. Linux and Windows artifacts are plain
executables; install them into the paths the bridge CLI probes (listed in
`src-gpui/README.md`).

## Android

Manual and local-first: release APKs are built on the maintainer's machine
(the Android signing key lives in gitignored `.signing/`), and
`scripts/release.sh` turns a version number into a tag, a push and a GitHub
Release carrying the APK. There is no CI pipeline of any kind — neither for
the release nor for deploying the web bundle.

## Versioning

Three-part semver on 0.x, mirroring `zcode-acp-server` (whose release-please
maps `feat:` → minor, `fix:` → patch — here the mapping is applied by hand):

- **Feature batch** (new UI / new capability, even one commit) → bump the
  MINOR: `0.3.x → 0.4.0`.
- **Fix-only** (bug fixes, no new capability) → bump the PATCH:
  `0.3.17 → 0.3.18`.
- Never retro-edit an already-built/released version; the next release
  carries the rule.

The rule exists so the number carries information: a minor change on the
left means "new capability, worth a look", a patch means "fixes only".

The version lives in FOUR carriers, bumped together: `package.json`,
`src-tauri/tauri.conf.json`, `src-tauri/Cargo.toml` and
`src-tauri/Cargo.lock` (the lock refreshes on the next cargo build — build
before committing the bump). Android's `versionCode` is derived from the
version string by the tauri CLI, so any forward bump stays
install-order-correct across minor/patch lines.

Commit style on `main`: `feat:` / `fix:` / `chore:` / `refactor:` — the
`chore: bump version to X.Y.Z` commit is the release boundary.

## Local test build

`bash scripts/build-android.sh` (or `--debug`) builds an aarch64-only APK
from the CURRENT version string in `src-tauri/tauri.conf.json` and copies it
to `dist/ZCode-ACP-v<version>-release.apk`. No commits, no tag — for
on-device verification before cutting a release.

### Gradle and Kotlin daemons

Gradle normally keeps a daemon alive after the build, and the Kotlin compiler
starts a second one; together they hold well over a gigabyte until the
machine reboots. This project is built from the CLI only, never from an IDE,
so the daemon's reuse benefit does not apply:

- `src-tauri/gen/android/gradle.properties` sets `org.gradle.daemon=false` and
  `kotlin.compiler.execution.strategy=in-process`, so a build does not leave a
  daemon behind in the first place.
- `scripts/build-android.sh` additionally stops both on exit — success or
  failure — via `./gradlew --stop` plus a `KotlinCompileDaemon` sweep. That
  trap is the backstop for a leftover from an earlier run, or for an IDE build
  that overrides the properties.

If a build is interrupted hard (SIGKILL, machine sleep), stop the stragglers
with `cd src-tauri/gen/android && ./gradlew --stop && pkill -f KotlinCompileDaemon`.

## Official release

`scripts/release.sh <version>` from a clean `main`:

1. Validates: tree clean, on `main`, `gh` authenticated, tag `v<version>`
   unused.
2. Bumps the four carriers, then builds the release APK FIRST — a failed
   build reverts the bump and aborts before anything is committed.
3. Commits `chore: bump version to <version>` (skipped when the version was
   already committed at that number, e.g. after a tested pre-release build),
   tags `v<version>`, pushes `main` + the tag, and creates the GitHub
   Release with the APK attached.
4. Rebuilds the desktop workbench so it reports the new version:
   `scripts/build-macos-gpui.sh` refreshes `dist/ZCode-acp.app` from the
   bumped `src-gpui/Cargo.toml`. The bundle has no release channel (see
   "Desktop workbench"), so this stays a local build; a failure here leaves
   the release shipped — rerun the script by hand.
