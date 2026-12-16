#!/usr/bin/env bash
# Build the Desktop Workbench (src-gpui) Linux executable into dist/ZCode-acp.
# Usage: scripts/build-linux-gpui.sh   (also `pnpm build:linux`)
# The bridge CLI (zcode-acp-server src/desktop-app.ts) probes the installed
# app at ~/.local/bin/ZCode-acp, /usr/local/bin/ZCode-acp and
# /opt/ZCode-acp/ZCode-acp, so the artifact is the plain executable renamed
# from cargo's `app` to the product name — no bundle wrapper.
set -euo pipefail
cd "$(dirname "$0")/.."

[[ "$(uname -s)" == "Linux" ]] || { echo "error: build-linux-gpui.sh runs on Linux only" >&2; exit 1; }

BIN="src-gpui/target/release/app"
# Stable name (no version suffix): each build overwrites the previous one,
# so an installed copy replaces cleanly.
OUT="dist/ZCode-acp"
# Follows the repo's main version (src-gpui workspace.package.version).
VERSION="$(sed -n 's/^version = "\(.*\)"$/\1/p' src-gpui/Cargo.toml | head -1)"

# gpui links libxkbcommon and fontconfig through pkg-config; fail before the
# long cargo build with the distro package names instead of a linker error.
if ! command -v pkg-config >/dev/null 2>&1 || ! pkg-config --exists xkbcommon fontconfig; then
  cat >&2 <<'MSG'
error: missing Linux build dependencies (pkg-config, libxkbcommon, fontconfig)
  Debian/Ubuntu: sudo apt-get install build-essential pkg-config libxkbcommon-dev libfontconfig1-dev
  Fedora:        sudo dnf install gcc pkgconf-pkg-config libxkbcommon-devel fontconfig-devel
MSG
  exit 1
fi

echo "==> building Desktop Workbench (release)"
cargo build --manifest-path src-gpui/Cargo.toml --release

[[ -x "${BIN}" ]] || { echo "error: no workbench binary produced" >&2; exit 1; }
mkdir -p dist
rm -f "${OUT}"
# The cargo binary is plain `app`; the installed name is the product name.
install -m 755 "${BIN}" "${OUT}"
echo "==> ${OUT} (${VERSION})"
du -sh "${OUT}" | awk '{print $1, $2}'
cat <<MSG
Install (pick one of the locations the bridge CLI probes):
  install -Dm755 ${OUT} ~/.local/bin/ZCode-acp
  sudo install -Dm755 ${OUT} /usr/local/bin/ZCode-acp
  sudo install -Dm755 ${OUT} /opt/ZCode-acp/ZCode-acp
MSG
# The executable is self-contained, but the cargo tree behind it is not small
# (debug + release easily 6G+) and fully regenerable — drop it so a build
# leaves only the installable artifact behind. `set -e` keeps this on the
# success path only; the cost is a cold (full-deps) rebuild next time.
cargo clean --manifest-path src-gpui/Cargo.toml
echo "==> cleaned src-gpui/target"
