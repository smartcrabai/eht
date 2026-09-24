#!/usr/bin/env bash
# Starts EHT in development.
#
# - Clears DYLD_LIBRARY_PATH: with Homebrew's lib directory on it, ImageIO
#   loads Homebrew's libpng instead of its own and Tauri's dev-only Dock icon
#   decode (NSImage initWithData on icons/icon.icns) dies with SIGBUS.
# - Exports every variable in the gitignored `.env.local` (e.g. OTEL_* to turn
#   on OpenTelemetry export).
set -euo pipefail

unset DYLD_LIBRARY_PATH DYLD_FALLBACK_LIBRARY_PATH DYLD_INSERT_LIBRARIES

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
if [[ -f "$root/.env.local" ]]; then
  set -a
  # shellcheck source=/dev/null
  source "$root/.env.local"
  set +a
fi

exec cargo run -p eht-gui "$@"
