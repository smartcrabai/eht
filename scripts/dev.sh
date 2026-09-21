#!/usr/bin/env bash
# Starts EHT in development. The only thing this adds over `cargo run -p
# eht-gui` is clearing DYLD_LIBRARY_PATH: with Homebrew's lib directory on it,
# ImageIO loads Homebrew's libpng instead of its own and Tauri's dev-only Dock
# icon decode (NSImage initWithData on icons/icon.icns) dies with SIGBUS.
set -euo pipefail

unset DYLD_LIBRARY_PATH DYLD_FALLBACK_LIBRARY_PATH DYLD_INSERT_LIBRARIES

exec cargo run -p eht-gui "$@"
