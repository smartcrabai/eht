#!/usr/bin/env bash
# The end-to-end tests (tests/e2e): fetch the pinned downloads, build eht as it
# is shipped, and run the scenes in a sandbox without network. See AGENTS.md.
#
#   scripts/e2e.sh [--repeat N] [--screenshots [DIR]] [-- test arguments]
#
# The pictures go to target/e2e-screenshots, which is cleared first. A DIR must
# be new or empty: they are copied into it, and nothing of yours is removed.
# EHT_E2E_BIN=path tests that eht instead of building one.
set -euo pipefail

cd "$(dirname "$0")/.."
# Where cargo puts what it builds, as its configuration has it.
target="$(cargo metadata --format-version 1 --no-deps | sed -n 's/.*"target_directory":"\([^"]*\)".*/\1/p')"
# The tests are told: cargo's build-dir can differ from it, and they cannot see it.
export EHT_E2E_ASSETS="${EHT_E2E_ASSETS:-$target/e2e-assets}"
repeat=1
pictures=""
copy_to=""
while [ $# -gt 0 ]; do
  case "$1" in
  --repeat)
    repeat="$2"
    shift 2
    ;;
  --screenshots)
    pictures="$target/e2e-screenshots"
    shift
    if [ $# -gt 0 ] && [[ $1 != -* ]]; then
      copy_to="$1"
      shift
      if [ -e "$copy_to" ] && { [ ! -d "$copy_to" ] || [ -n "$(ls -A "$copy_to")" ]; }; then
        echo "e2e: $copy_to is not an empty directory; give a new or empty one" >&2
        exit 1
      fi
    fi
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

if [ -n "$pictures" ]; then
  rm -rf "$pictures"
  export EHT_E2E_SCREENSHOTS="$pictures"
fi
# Copied here, outside the sandbox of the tests, and also when a scene failed.
if [ -n "$copy_to" ]; then
  trap 'if [ -d "$pictures" ]; then mkdir -p "$copy_to" && cp "$pictures"/*.png "$copy_to"/; fi' EXIT
fi

for ((run = 1; run <= repeat; run++)); do
  [ "$repeat" -eq 1 ] || echo "== run $run of $repeat"
  cargo test --locked --test e2e -- "$@"
done

[ -z "${EHT_E2E_SCREENSHOTS:-}" ] || echo "screenshots: ${copy_to:-$EHT_E2E_SCREENSHOTS}"
