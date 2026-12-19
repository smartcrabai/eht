# Adopt Tauri v2 for the application shell

Use Tauri v2 as EHT's GUI shell. The backend is Rust (the `eht` crate), and the frontend is served as plain ES modules without a bundler through `frontendDist`, calling `invoke`/`listen` from `window.__TAURI__` with `withGlobalTauri`. Pushes to the UI travel on a single Tauri event, `eht://event`, carrying `{event, payload}` instead of a localhost WebSocket. Deno Desktop (ADR-0003) was rejected because, while still experimental, it would require custom scripts for distribution essentials such as signing, notarization, and installer generation; Electron was rejected because of the weight of bundling a runtime and its inability to leverage the Rust-side assets. Tauri is stable and provides bundling, updating, and signing, while allowing the WebSocket layer that managed ephemeral ports and authentication tokens to be removed wholesale.

## Superseded

ADR-0016 replaces the Tauri shell with a terminal UI.
