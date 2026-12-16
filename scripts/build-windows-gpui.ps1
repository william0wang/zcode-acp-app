# Build the Desktop Workbench (src-gpui) Windows executable into dist\ZCode-acp.exe.
# Usage: scripts\build-windows-gpui.ps1   (also `pnpm build:windows`)
# The bridge CLI (zcode-acp-server src/desktop-app.ts) probes the installed
# app at %LOCALAPPDATA%\Programs\ZCode ACP\ZCode-acp.exe and
# %ProgramFiles%\ZCode ACP\ZCode-acp.exe, so the artifact is the plain .exe
# renamed from cargo's app.exe to the product name — no installer wrapper.
$ErrorActionPreference = "Stop"
if ($env:OS -ne "Windows_NT") { throw "build-windows-gpui.ps1 runs on Windows only" }
Set-Location (Join-Path $PSScriptRoot "..")

$bin = "src-gpui\target\release\app.exe"
# Stable name (no version suffix): each build overwrites the previous one,
# so an installed copy replaces cleanly.
$out = "dist\ZCode-acp.exe"
# Follows the repo's main version (src-gpui workspace.package.version).
$version = (Select-String -Path "src-gpui\Cargo.toml" -Pattern '^version = "(.+)"$' | Select-Object -First 1).Matches[0].Groups[1].Value

Write-Host "==> building Desktop Workbench (release)"
cargo build --manifest-path src-gpui/Cargo.toml --release
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

if (-not (Test-Path $bin)) { throw "no workbench binary produced" }
New-Item -ItemType Directory -Force -Path "dist" | Out-Null
Copy-Item -Force $bin $out
Write-Host "==> $out ($version)"
$size = [math]::Round((Get-Item $out).Length / 1MB, 1)
Write-Host "$size MB $out"
Write-Host 'Install (pick one of the locations the bridge CLI probes):'
Write-Host "  New-Item -ItemType Directory -Force `"$env:LOCALAPPDATA\Programs\ZCode ACP`" | Out-Null"
Write-Host "  Copy-Item -Force $out `"$env:LOCALAPPDATA\Programs\ZCode ACP\ZCode-acp.exe`""
Write-Host "  or copy it to `"$env:ProgramFiles\ZCode ACP\ZCode-acp.exe`" as administrator"
# The executable is self-contained, but the cargo tree behind it is not small
# (debug + release easily 6G+) and fully regenerable — drop it so a build
# leaves only the installable artifact behind.
cargo clean --manifest-path src-gpui/Cargo.toml
if ($LASTEXITCODE -ne 0) { throw "cargo clean failed" }
Write-Host "==> cleaned src-gpui\target"
