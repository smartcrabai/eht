# Consolidate Providers into jcode alone

**Status: Superseded by ADR-0015.**

EHT now drives turns through the official Rust `jcode-sdk` pinned to `https://github.com/1jehuang/jcode`, tag `v0.88.0`, using the user's shared jcode runtime instead of spawning `jcode run --ndjson` for every turn. The runtime API must advertise `session_tools` (`jcode >= 0.88.0`); EHT checks that capability instead of the local executable version because an already-running shared daemon may be older than the binary. The CLI auth-status probe remains because the SDK has no authenticated-provider status API. Provider selection and Fast service-tier gaps are documented in ADR-0015.
