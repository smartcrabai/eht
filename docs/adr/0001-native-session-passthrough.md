# Treat jcode Sessions in their native form without conversion

EHT treats jcode's native session as authoritative and stores only its session id (`nativeRef`) in `<workspace>/.eht/sessions.json`; it does not convert conversation content into an EHT transcript. EHT creates and attaches sessions through `jcode-sdk` v0.88.0 against the user's shared jcode runtime and home, rather than launching `jcode run --resume`. The SDK has `attach_session`, but compatibility with sessions created by the CLI and the ability to resume SDK-created sessions with plain `jcode --resume` have not been verified and are not guaranteed. The EHT index can diverge from jcode's actual state (for example, if a session is deleted); EHT reports an error if attach fails.

## Superseded

ADR-0028 moves the session index out of the workspace: `sessions.json` lives
under `$XDG_STATE_HOME/eht/workspaces/<slug>-<hash8>/` (default
`~/.local/state/eht/...`), not `<workspace>/.eht/`.
