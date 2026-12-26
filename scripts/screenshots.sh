#!/usr/bin/env bash
# A PNG of every scene of the end-to-end tests, in target/e2e-screenshots (or
# the new or empty directory given).
set -euo pipefail

exec "$(dirname "$0")/e2e.sh" --screenshots "$@"
