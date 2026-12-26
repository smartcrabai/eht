# Agent notes

EHT is a terminal UI for the jcode coding agent. Terms are in `CONTEXT.md`,
decisions in `docs/adr/`.

## Checks

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
scripts/e2e.sh
```

## End-to-end tests

`tests/e2e` runs the `eht` binary, built with the `dist` profile, on a PTY with
a pinned real jcode. Only the model is fake (an OpenAI-compatible server on
loopback), and a terminal emulator reads the screen.

```sh
scripts/e2e.sh                        # all scenes
scripts/e2e.sh -- model_list          # scenes whose name holds this
scripts/e2e.sh --repeat 20            # one build, 20 runs
scripts/screenshots.sh                # PNGs in target/e2e-screenshots
```

The first run downloads jcode and the fonts (`scripts/e2e-assets.sh`). Linux
needs `unshare` with unprivileged user namespaces, macOS `sandbox-exec`.
On macOS the two scenes that use jcode's `bash` tool fail with `could not load
saved cloud environment`; this is not yet explained.
Without the downloads, `cargo test` says that the scenes were not run.

CI runs the scenes once. While the description of a pull request holds
`[e2e x20]`, a push to it runs them 20 times; take it out afterwards, the
runners are shared.

To add a scene, write a function in `tests/e2e/scenarios.rs`, list it in
`scenes!`, and say above it what breaks it. Script the model with
`sandbox.model.on(words, reply)`, wait with `Term::wait_*`, take a picture with
`term.shot(name)` once the screen is what you want to show, and end with
`term.quit()` and `sandbox.model.assert_done()`.

One scene is not all real jcode: jcode frees a failed Session too quickly to
hit the defect of #45 on purpose, so `tests/e2e/proxy.rs` injects its refusal
between eht and jcode. That scene does not show when jcode refuses, only what
eht does then.

## Rules

- Nothing leaves the machine. Do not weaken `tests/e2e/guard.rs`, and add no
  way to run a scene without it.
- No sleeping to wait for something: wait for what the screen or the process
  shows, with a deadline.
- Never touch real data. Every process of a scene gets the environment of
  `Sandbox::env`, built from nothing, with every directory inside the sandbox.
- A failing scene is a bug to find. Do not retry it until it passes.
- A pull request that changes what the screen shows attaches the pictures
  from `scripts/screenshots.sh`, before and after. Push them to a branch that is
  never merged; do not commit images to `main`.
