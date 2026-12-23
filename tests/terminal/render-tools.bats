#!/usr/bin/env bats
# Run with: bats tests/terminal/render-tools.bats
# Requires Expect 5.45 and GNU Screen (used as a headless VT emulator).
# For Alloy approval, use Java 17+ and set EHT_ALLOY_JAR to the absolute path
# of the Alloy 6.2.0 distribution JAR. The test does not download it.

setup() {
  export LC_ALL=en_US.UTF-8 OTEL_SDK_DISABLED=true
  repo=$(cd "$BATS_TEST_DIRNAME/../.." && pwd)
  bins=${EHT_BIN_DIR:-"$repo/target/debug"}
  if [[ ! -d "$bins" ]]; then
    echo "Build the binaries with cargo build --locked --bins" >&2
    return 1
  fi
  bins=$(cd "$bins" && pwd)
  for tool in expect screen; do
    command -v "$tool" >/dev/null || { echo "$tool is required" >&2; return 1; }
  done
  for binary in eht eht-fake-harness; do
    [[ -x "$bins/$binary" ]] || { echo "Build the binaries with cargo build --locked --bins" >&2; return 1; }
  done
}

start_fixture() {
  # macOS Unix sockets have a short path limit. Keep all state isolated.
  sandbox=$(mktemp -d /tmp/eht-pty.XXXXXXXX)
  export JCODE_API_SOCKET="$sandbox/api.sock"
  export HOME="$sandbox/home"
  export XDG_CONFIG_HOME="$sandbox/config" XDG_DATA_HOME="$sandbox/data" XDG_STATE_HOME="$sandbox/state"
  export SCREENDIR="$sandbox/screen"
  unset STY WINDOW
  workspace="$sandbox/画面"
  mkdir -p "$SCREENDIR" "$workspace" "$HOME"
  chmod 700 "$SCREENDIR"
  if [[ ${1:-} == render-alloy-approval ]]; then
    # Do not let a host terminal-browser installation bypass the TUI path.
    mkdir -p "$workspace/.eht" "$sandbox/terminal-path"
    printf 'modes:\n  alloy: true\n' >"$workspace/.eht/config.yaml"
    ln -s "$(command -v java)" "$sandbox/terminal-path/java"
    if command -v git >/dev/null; then
      ln -s "$(command -v git)" "$sandbox/terminal-path/git"
    fi
  fi
  # Creating a Session asks the jcode CLI for its login state. Answer that probe
  # here so the test needs neither an installed jcode nor a provider login.
  cat >"$sandbox/jcode" <<'JCODE'
#!/bin/sh
echo '{"any_available":true,"providers":[{"id":"fake","display_name":"Fake","status":"available"}]}'
JCODE
  chmod 700 "$sandbox/jcode"
  export EHT_JCODE_BINARY="$sandbox/jcode"
  "$bins/eht-fake-harness" >"$sandbox/harness.log" 2>&1 3>&- &
  harness_pid=$!
  for ((i = 0; i < 100; i++)); do
    [[ ! -S "$JCODE_API_SOCKET" ]] || return 0
    kill -0 "$harness_pid" 2>/dev/null || break
    sleep .05
  done
  echo "Fake harness did not create $JCODE_API_SOCKET" >&2
  cat "$sandbox/harness.log" >&2
  return 1
}

teardown() {
  if [[ -n ${harness_pid:-} ]]; then
    kill "$harness_pid" 2>/dev/null || true
    wait "$harness_pid" 2>/dev/null || true
    unset harness_pid
  fi
  if [[ -n ${sandbox:-} ]]; then
    for size in 100x30 76x24; do
      screen -S "eht-$size" -X quit >/dev/null 2>&1 || true
    done
    rm -rf "$sandbox"
    unset sandbox
  fi
}

run_at_both_sizes() {
  local scenario=$1 approval_key=${2:-} failed=0 width height
  for width in 100 76; do
    case "$width" in
      100) height=30 ;;
      76) height=24 ;;
    esac
    start_fixture "$scenario" || return 1
    run expect -f "$BATS_TEST_DIRNAME/render-tools.exp" "$bins/eht" "$workspace" "$sandbox" "$width" "$height" "$scenario" "$approval_key"
    if [[ $status -ne 0 ]]; then
      printf '%s\n' "$output" >&2
      failed=1
    fi
    teardown
  done
  [[ $failed -eq 0 ]]
}

@test "eht renders separate tool calls with their own ordered result rows at two PTY sizes" {
  run_at_both_sizes render-tools
}

@test "footer, ? help, workflow hint and compact reads match the screens at two PTY sizes" {
  run_at_both_sizes render-compact
}

@test "terminal-only Alloy approval keeps controls visible at two PTY sizes" {
  [[ -n ${EHT_ALLOY_JAR:-} ]] || skip 'Set EHT_ALLOY_JAR to an absolute path to the Alloy 6.2.0 distribution JAR'
  if [[ $EHT_ALLOY_JAR != /* || ! -r $EHT_ALLOY_JAR ]]; then
    echo 'EHT_ALLOY_JAR must name a readable JAR at an absolute path' >&2
    return 1
  fi
  command -v java >/dev/null || { echo 'Java 17 or newer is required' >&2; return 1; }
  local failed=0
  run_at_both_sizes render-alloy-approval enter || failed=1
  run_at_both_sizes render-alloy-approval digit || failed=1
  [[ $failed -eq 0 ]]
}

run_composer_at_both_sizes() {
  local scenario=$1 size failed=0
  start_fixture "composer-$scenario" || return 1
  for size in 100x30 76x24; do
    run expect -f "$BATS_TEST_DIRNAME/composer.exp" "$bins/eht" "$workspace" "${size%x*}" "${size#*x}" "$scenario"
    if [[ $status -ne 0 ]]; then
      printf '%s: %s\n' "$size" "$output" >&2
      failed=1
    fi
  done
  [[ $failed -eq 0 ]]
}

@test "bracketed multiline paste stays in the composer until Enter" {
  run_composer_at_both_sizes paste
}

@test "normal TUI exit releases the terminal modes" {
  run_composer_at_both_sizes cleanup
}

@test "mouse wheel scrolls the transcript away from the tail" {
  run_composer_at_both_sizes wheel
}

@test "/copy writes the latest assistant response to the terminal clipboard" {
  run_composer_at_both_sizes copy
}

@test "an input entered during a turn is queued, and Esc returns it to the composer" {
  run_composer_at_both_sizes steering
}

@test "a permission request is answered in the dock" {
  run_composer_at_both_sizes permission
}
