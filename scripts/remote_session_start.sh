#!/usr/bin/env bash
# Warms the Cargo dependency cache on remote agent sessions so the first
# `cargo check` is not a cold download. No-op locally.
set -euo pipefail

[ "${CLAUDE_CODE_REMOTE:-}" = "true" ] || exit 0

cargo fetch --locked || cargo fetch
