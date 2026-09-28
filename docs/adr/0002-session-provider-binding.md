# Session は生成時のProviderに生涯固定

**Status: Superseded by ADR-0015.**

## SDK migration impact

The former CLI implementation bound a concrete provider at session creation and reused it on each turn; `auto` left selection to jcode. That contract does not carry over to the SDK: `jcode-sdk` v0.88.0 session creation has no provider-selection field, and the SDK provider catalog is not an authenticated-status report. EHT retains the CLI `auth status --json` probe to display authenticated providers, but this does not bind one to a session. EHT cannot promise provider selection or the old session-provider binding behavior; see ADR-0015.
