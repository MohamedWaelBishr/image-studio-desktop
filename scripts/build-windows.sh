#!/usr/bin/env bash
# Cross-build Image Studio for Windows 11 (x86_64-pc-windows-msvc) from macOS,
# including the NSIS installer, without a Windows machine.
#
# How it works: cargo-xwin downloads the Microsoft CRT and Windows SDK
# (headers + import libraries; you accept Microsoft's licence by using it,
# cached in ~/Library/Caches/cargo-xwin) and drives clang-cl / lld-link /
# llvm-rc from Homebrew LLVM. The Tauri CLI then runs makensis to package
# the installer (Tauri documents this as experimental; only NSIS works off
# Windows, no MSI).
#
# One-time setup:
#   brew install llvm lld nsis          # llvm is keg-only: added to PATH below
#   rustup target add x86_64-pc-windows-msvc
#   cargo install --locked cargo-xwin
#   npm ci                              # Tauri CLI
#
# Usage:
#   scripts/build-windows.sh            # exe + NSIS installer
#   scripts/build-windows.sh --exe-only # just the release exe (no bundling)
#
# Output (CARGO_TARGET_DIR defaults to target-windows so it never fights the
# macOS build for the cargo lock):
#   target-windows/x86_64-pc-windows-msvc/release/image-studio.exe
#   target-windows/x86_64-pc-windows-msvc/release/bundle/nsis/Image Studio_<version>_x64-setup.exe
#
# The result is unsigned (SmartScreen: "More info" -> "Run anyway"). Release
# builds for users still come from the Windows runner in
# .github/workflows/build.yml; this script is for checking that the Windows
# build works from a Mac.
set -euo pipefail

root="$(cd "$(dirname "$0")/.." && pwd)"
cd "$root"

target=x86_64-pc-windows-msvc
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target-windows}"
export PATH="$HOME/.cargo/bin:$PATH"

if command -v brew >/dev/null 2>&1; then
  for formula in llvm lld; do
    prefix="$(brew --prefix "$formula" 2>/dev/null || true)"
    if [ -n "$prefix" ] && [ -d "$prefix/bin" ]; then
      export PATH="$prefix/bin:$PATH"
    fi
  done
fi

missing=()
for tool in clang-cl lld-link llvm-rc llvm-lib cargo-xwin; do
  command -v "$tool" >/dev/null 2>&1 || missing+=("$tool")
done
if [ "${1:-}" != "--exe-only" ]; then
  command -v makensis >/dev/null 2>&1 || missing+=("makensis (brew install nsis)")
  [ -x node_modules/.bin/tauri ] || missing+=("Tauri CLI (npm ci)")
fi
if [ "${#missing[@]}" -gt 0 ]; then
  echo "Missing tools: ${missing[*]}" >&2
  echo "See the setup notes at the top of $0." >&2
  exit 1
fi
rustup target list --installed 2>/dev/null | grep -qx "$target" || rustup target add "$target"

if [ "${1:-}" = "--exe-only" ]; then
  # `custom-protocol` is what `tauri build` turns on: the app then serves the
  # bundled frontendDist instead of expecting a dev server.
  cargo xwin build --release --target "$target" -p image-studio --features custom-protocol
  ls -l "$CARGO_TARGET_DIR/$target/release/image-studio.exe"
else
  npx tauri build --runner cargo-xwin --target "$target"
  ls -l "$CARGO_TARGET_DIR/$target/release/image-studio.exe" "$CARGO_TARGET_DIR/$target/release/bundle/nsis/"*.exe
fi
