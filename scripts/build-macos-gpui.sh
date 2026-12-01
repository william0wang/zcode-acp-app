#!/usr/bin/env bash
# Build the Desktop Workbench (src-gpui) macOS app bundle into dist/.
# Usage: scripts/build-macos-gpui.sh   (also `pnpm build:macos`)
# No Developer ID, no notarization: runs as built on the build machine;
# elsewhere Gatekeeper needs a one-time right-click -> Open. Code signing is
# opt-in and local to each machine (see the codesign step at the end).
# Bundles the .app only: dmg wrapping adds nothing over the .app and breaks
# in headless/sandboxed shells.
# Product name: ZCode-acp.app, no desktop suffix — the gpui workbench IS the
# desktop product line (requirements .zcode/docs/desktop-parity-requirements.md);
# the old Tauri WebView shell build is retired (Android is the Tauri target).
set -euo pipefail
cd "$(dirname "$0")/.."

BIN="src-gpui/target/release/app"
# Stable name (no version suffix): each build overwrites the previous one,
# so the app replaces cleanly in /Applications / dock / Launchpad.
OUT="dist/ZCode-acp.app"
# Follows the repo's main version (src-gpui workspace.package.version).
VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' src-gpui/Cargo.toml | head -1)"

# Signing identity for the codesign step at the end; empty = leave the bundle
# as the linker signed it. Read up front so a broken file fails before the
# build, not after it.
SIGN_IDENTITY=""
if [[ -f .signing/macos.properties ]]; then
  SIGN_IDENTITY="$(sed -n 's/^identity=//p' .signing/macos.properties | head -1)"
  [[ -n "${SIGN_IDENTITY}" ]] || { echo "error: no identity= line in .signing/macos.properties" >&2; exit 1; }
fi

echo "==> building Desktop Workbench (release)"
cargo build --manifest-path src-gpui/Cargo.toml --release

[[ -x "${BIN}" ]] || { echo "error: no workbench binary produced" >&2; exit 1; }
rm -rf "${OUT}"
mkdir -p "${OUT}/Contents/MacOS" "${OUT}/Contents/Resources"
# ditto, not cp: preserves bundle permissions/metadata the app needs.
# The cargo binary is plain `app`; the bundle renames it to the product name.
ditto "${BIN}" "${OUT}/Contents/MacOS/zcode-acp"
# icon-macos.icns (gen-icon.mjs): the padded macOS variant — full-bleed
# icon.icns renders a ring larger than every neighbor in the Dock.
ditto src-tauri/icons/icon-macos.icns "${OUT}/Contents/Resources/AppIcon.icns"
cat > "${OUT}/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleName</key>
	<string>ZCode ACP</string>
	<key>CFBundleDisplayName</key>
	<string>ZCode ACP</string>
	<key>CFBundleExecutable</key>
	<string>zcode-acp</string>
	<key>CFBundleIdentifier</key>
	<string>app.zcode.acp</string>
	<key>CFBundleVersion</key>
	<string>${VERSION}</string>
	<key>CFBundleShortVersionString</key>
	<string>${VERSION}</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleIconFile</key>
	<string>AppIcon</string>
	<key>LSMinimumSystemVersion</key>
	<string>11.0</string>
	<key>NSHighResolutionCapable</key>
	<true/>
</dict>
</plist>
PLIST

# Sign the assembled bundle with the local identity, if one is configured:
# `.signing/macos.properties` (gitignored, like the Android key next to it)
# names a code-signing identity that lives in the build machine's keychain,
# e.g. a self-signed certificate:
#   identity=My Dev Cert
# macOS binds its permission grants (Downloads, ...) to the app's designated
# requirement. Left alone, the bundle carries only the linker's ad-hoc
# signature, whose requirement is the code hash: every build was a new app to
# the system and it re-prompted after each install. A certificate gives a
# stable identity (bundle id + certificate leaf) across rebuilds. A name the
# keychain does not hold fails the build instead of shipping an unsigned bundle.
if [[ -n "${SIGN_IDENTITY}" ]]; then
  echo "==> codesign (${SIGN_IDENTITY})"
  codesign --force --sign "${SIGN_IDENTITY}" --identifier app.zcode.acp "${OUT}"
  codesign --verify --strict "${OUT}"
fi
echo "==> ${OUT} (${VERSION})"
du -sh "${OUT}" | awk '{print $1, $2}'
# The bundle is self-contained, but the cargo tree behind it is not small
# (debug + release easily 6G+) and fully regenerable — drop it so a build
# leaves only the installable artifact behind. `set -e` keeps this on the
# success path only; the cost is a cold (full-deps) rebuild next time.
cargo clean --manifest-path src-gpui/Cargo.toml
echo "==> cleaned src-gpui/target"
