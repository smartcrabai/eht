# Replace the CLI driver and MCP bridge with jcode-sdk

**Status: Accepted.** Use the official Rust `jcode-sdk` v0.88.0 for EHT session turns and session-scoped custom tools. The required dependency is:

```toml
jcode-sdk = { git = "https://github.com/1jehuang/jcode", tag = "v0.88.0" }
```

The connected jcode runtime must advertise `session_tools` (`jcode >= 0.88.0`); EHT checks that capability during startup rather than probing the local executable version, because EHT talks to the shared runtime and a newer binary does not upgrade a daemon already running. The SDK still requires the `jcode` executable to start a missing runtime. EHT retains only `jcode --no-update auth status --json` to display authenticated providers: the SDK's provider catalog does not report authentication state. Turn execution no longer uses `jcode run --ndjson`.

If the capability is missing, EHT reports the API bridge identity and recommends `jcode server reload`; it never restarts or kills a user-owned daemon.

## Shared runtime and sessions

The SDK operates against the user's shared jcode runtime and effective home (`$JCODE_HOME` when set, otherwise `~/.jcode`). EHT keeps its workspace-local `.eht/sessions.json` index with native jcode session ids, creates sessions through the SDK, and reconnects with `attach_session`. Reattachment of an EHT-created SDK session after an EHT restart was verified against jcode v0.88.0. The SDK tool configuration is in memory, so EHT reapplies it after attach/reconnect and before turns.

Compatibility across CLI-created sessions is not established: attaching an existing CLI-created session from EHT and resuming an SDK-created session with plain `jcode --resume` remain unverified and are not guaranteed.

## Tool delivery and Plan Mode

EHT supplies its custom tools with SDK session tool definitions and handles the session-scoped tool-call events. It does not write an EHT server entry to `$JCODE_HOME/mcp.json`, launch an EHT `mcp-bridge` subprocess, or use the former stdio MCP/UDS relay. EHT tools are available only inside EHT SDK sessions where they are configured; they are not registered for the plain jcode TUI. EHT leaves the user's MCP configuration untouched.

For EHT's Plan Mode, `configure_tools` supports an enabled allowlist and a
disabled-tool list, but has no named `minimal` profile. EHT explicitly allows
only its safe Plan Mode tools, disables all workspace-mutating tools (including
`replace`), adds the Plan presentation tool, and verifies the result with
`list_tools`. Ordinary turns leave `enabled` unset so jcode's default tools
remain available alongside EHT tools. Plan Mode is distinct from jcode's
native Plan/Act permission mode.

## Provider, model, Fast, and cancellation limits

The SDK's custom-tool callback has a fixed 120-second deadline. EHT preserves
long human waits by returning a continuation result before that deadline; the
result instructs the model to call `eht_question` again with the same
arguments. EHT keeps the same question modal and answer state across calls,
including answers received between calls. The approvals that `eht_plan`,
`eht_spec`, and `eht_workflow` ask for work the same way: the repeated call goes
on with the question it already asked. A question ends with its turn, because no
later call would fetch the answer.

SDK session creation has no provider-selection field, and the SDK provider catalog is not authenticated status. The retained auth-status probe can show signed-in providers but cannot bind one to an SDK-created session; EHT therefore cannot promise the old provider picker or per-session provider-binding behavior. Model changes and reasoning effort can be applied through SDK session APIs; they do not change an already-running turn. The SDK has no API to clear a persisted reasoning override, so EHT rejects resetting an explicit effort to the inherited default and leaves the explicit `None` choice available.

The former `JCODE_OPENAI_SERVICE_TIER=priority|off` per-turn setting has no SDK per-turn equivalent. EHT cannot promise OpenAI priority-tier processing or preserve the former Codex Fast toggle semantics.

`JcodeClient::cancel(session_id)` requests cancellation through the harness. It is not equivalent to the old process-group `SIGKILL`: EHT cannot promise that cancellation forcibly kills every running tool subprocess. Callers should treat the turn as canceled by the API without assuming the old process-tree termination side effect.

The SDK's shared-runtime connector also has no per-turn equivalent for the old
`--no-update`, `--no-selfdev`, or `JCODE_NO_TELEMETRY=1` subprocess settings.
EHT keeps its own OpenTelemetry turn/tool metrics, while jcode daemon update and
telemetry policy now follows the user's shared runtime rather than an isolated
EHT child environment.

## Sessions without a prompt

jcode stores a session once it has a message. It drops an unstored one 30 seconds
after its last client disconnects, so EHT keeps the connection that created a
Session until its first prompt is sent, and uses it for that Session meanwhile.
If the native session is gone anyway, after a daemon restart or an earlier EHT
process, EHT creates a new one. It does so only for a Session that never had a
prompt (`unsent` in the index; unrecorded in older indexes) and whose native id
is not among the stored sessions. The Session keeps its id, model, and effort.

## Consequences

This cutover removes the per-turn CLI/NDJSON driver and app-wide MCP bridge while retaining the user's jcode binary, shared authentication, and session runtime. The deliberate gaps are native-session cross-client compatibility, provider binding, Fast service-tier control, exact Plan allowlist parity, per-turn update/selfdev/telemetry flags, and forceful process-tree cancellation; none should be documented as guaranteed without verification.

## Superseded

ADR-0032 narrows "EHT leaves the user's MCP configuration untouched": EHT still
registers no server of its own, but `/mcp` now edits the MCP config when the user
asks for it.

ADR-0028 moves the session index out of the workspace: it is no longer
workspace-local `.eht/sessions.json` but `sessions.json` under
`$XDG_STATE_HOME/eht/workspaces/<slug>-<hash8>/` (default
`~/.local/state/eht/...`).
