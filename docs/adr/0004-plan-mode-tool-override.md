# Enforce Plan Mode with jcode's tool restriction flags

**Status: Superseded by ADR-0015.**

The former CLI implementation passed `--tool-profile minimal` and disabled `bash,write,edit,multiedit,apply_patch,patch`, with EHT's Plan tool supplied through MCP. Under the SDK, Plan Mode uses `configure_tools` with an explicit enabled allowlist and disabled-tool list, registers the Plan tool as a session custom tool, and disables all workspace-mutating tools including `replace`. The SDK has no `minimal` profile option, so this is not claimed to be equivalent to the former profile; the actual tool inventory is checked with `list_tools`. Ordinary turns leave the enabled allowlist unset to preserve jcode's defaults. Tool configuration is memory-only and is reapplied after attach/reconnect and before turns. EHT Plan Mode remains distinct from jcode's native Plan/Act mode.
