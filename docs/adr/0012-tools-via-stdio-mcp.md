# Supply EHT tools only through a stdio MCP server

**Status: Superseded by ADR-0015.**

The former stdio MCP bridge is removed. EHT registers its tools as SDK custom tools on EHT sessions and handles SDK tool-call events in the app; it does not relaunch itself as `mcp-bridge`, relay over a UDS, or register an EHT server in `$JCODE_HOME/mcp.json`. These tools are available only in EHT sessions where they are configured, not in plain jcode TUI sessions. The user's MCP configuration is not modified.
