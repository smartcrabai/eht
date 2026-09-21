# EHT

A desktop GUI app that operates the coding agent
[jcode](https://jcode.sh) and layers its own UX, including HTML generation,
questions, and Plan Mode. Tauri v2 shell + Rust backend.

See [CONTEXT.md](CONTEXT.md) and [docs/adr/](docs/adr/) for terminology and design
decisions.

## Prerequisites

- jcode **0.84.0 or later** must be available as `jcode` on `PATH`, unless
  `EHT_JCODE_BINARY` points to the executable (`brew install jcode` or
  https://jcode.sh). EHT does not bundle jcode.
- Rust stable (selected by `rust-toolchain.toml`).
- Linux only: `libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev
  librsvg2-dev libsoup-3.0-dev pkg-config`.

## Authentication

EHT does not read or write the user's `~/.jcode`; it has a dedicated
`JCODE_HOME` (ADR-0013). Therefore, authenticate against EHT's home:

```sh
# macOS
JCODE_HOME="$HOME/Library/Application Support/eht/jcode-home" JCODE_NO_TELEMETRY=1 jcode --no-update login <provider>
# Linux
JCODE_HOME="${XDG_DATA_HOME:-$HOME/.local/share}/eht/jcode-home" JCODE_NO_TELEMETRY=1 jcode --no-update login <provider>
```

The GUI's Authentication section shows the actual storage location and
provider-specific login commands.
Copy the command, authenticate in a terminal, then refresh auth status to
update the list.
When `EHT_DATA_DIR` is set, the storage location is `$EHT_DATA_DIR/jcode-home`.
Authentication files are not shared or copied with ordinary jcode or cruise.
As with cruise, API key environment variables for explicitly selected providers
are inherited by child processes.

## Session settings

- **Codex Fast**: OpenAI priority processing. ON sets
  `JCODE_OPENAI_SERVICE_TIER=priority`; OFF sets `off`. Usage and cost may
  increase. The GUI setting takes precedence over the same variable in the
  parent environment.
- **Reasoning**: `none` / `minimal` / `low` / `medium` / `high` / `xhigh` / `max`.
  Supported values depend on the provider and model. Default inherits jcode's
  configuration and the parent environment; None explicitly sets `none`. The
  selected value is passed to the OpenAI/Anthropic reasoning environment
  variables.
- Model, Fast, and Reasoning are saved per Session and take effect **from the
  next turn**. They do not change a running turn or settings for another
  Session.

## Development

```sh
./scripts/dev.sh                     # start the app (clears DYLD_* first)
cargo run -p eht-gui                 # start the app directly
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

macOS: a `DYLD_LIBRARY_PATH` that contains Homebrew's `lib` makes ImageIO load
Homebrew's libpng, and Tauri's dev-only Dock icon decode then crashes with
`SIGBUS`. `scripts/dev.sh` unsets those variables; bundled builds are
unaffected.

## Build

```sh
cargo install tauri-cli --version "^2"   # first time only
cargo tauri build                        # .app/.dmg (macOS) / AppImage・deb (Linux)
```
