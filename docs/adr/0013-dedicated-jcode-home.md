# Give EHT its own JCODE_HOME and never touch the user's ~/.jcode

EHT will neither read nor write the user's `~/.jcode`; its dedicated `JCODE_HOME` is normally `<data_dir>/eht/jcode-home`, or `$EHT_DATA_DIR/jcode-home` when `EHT_DATA_DIR` is set, with `mcp.json`, credentials, and session files all stored below it. EHT always passes this `JCODE_HOME` to jcode child processes, so users authenticate by copying `JCODE_HOME=<that path> jcode login <provider>` and running it as-is; `--resume` for a Session started in EHT likewise works only with the same `JCODE_HOME`. We rejected sharing the user's existing home because writing an `eht` server to `mcp.json` would expose EHT-only tools in the user's jcode TUI, while changes to the user's settings could silently break EHT's tool delivery, creating two-way contamination. The extra authentication step is a reasonable cost for the reproducibility guaranteed by this isolation.

## Superseded

ADR-0014 makes EHT ride on jcode's default authentication: the user's own jcode
home is used, and EHT never sets JCODE_HOME.
