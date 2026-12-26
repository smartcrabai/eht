#!/usr/bin/env bash
# The end-to-end tests (tests/e2e): fetch the pinned downloads, build eht as it
# is shipped, and run the scenes in a sandbox without network. See AGENTS.md.
#
#   scripts/e2e.sh [--repeat N] [--screenshots [DIR]] [-- test arguments]
#
# EHT_E2E_BIN=path tests that eht instead of building one.
set -euo pipefail

cd "$(dirname "$0")/.."
target="${CARGO_TARGET_DIR:-target}"
repeat=1
while [ $# -gt 0 ]; do
  case "$1" in
  --repeat)
    repeat="$2"
    shift 2
    ;;
  --screenshots)
    dir="$target/e2e-screenshots"
    shift
    if [ $# -gt 0 ] && [[ $1 != -* ]]; then
      dir="$1"
      shift
    fi
    rm -rf "$dir"
    export EHT_E2E_SCREENSHOTS="$PWD/$dir"
    [[ $dir == /* ]] && export EHT_E2E_SCREENSHOTS="$dir"
    ;;
  --)
    shift
    break
    ;;
  *) break ;;
  esac
done

scripts/e2e-assets.sh

# The network is only needed up to here.
if [ -z "${EHT_E2E_BIN:-}" ]; then
  cargo build --profile dist --bin eht --locked
  export EHT_E2E_BIN="$target/dist/eht"
fi
export EHT_E2E=require

for ((run = 1; run <= repeat; run++)); do
  [ "$repeat" -eq 1 ] || echo "== run $run of $repeat"
  cargo test --locked --test e2e -- "$@"
done

[ -z "${EHT_E2E_SCREENSHOTS:-}" ] || echo "screenshots: $EHT_E2E_SCREENSHOTS"
