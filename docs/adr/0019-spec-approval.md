# Spec approval: Quint diagrams and Alloy sources

**Status: Accepted.**

When `modes.quint` or `modes.alloy` is set in `config.yaml`, the PlanGoal
planning preamble requires a formal specification before the plan: the model
submits it through the `eht_spec` tool, EHT verifies it, and the user approves
or requests changes. Revision feedback returns to the model as the tool error,
so the loop is regenerate-and-resubmit; approval returns the verification log.
The ordering itself is prompt-level — the plan tool does not hard-require a
prior approval; `tests/formal/spec_approval.qnt` models the intended protocol.

Quint specs must be self-contained (no imports) and carry
`diagram = [state |-> ..., via |-> ...]`-style annotations (a record field
`{state, via}` per state) so the renderer can draw the state machine: the
pipeline is typecheck → `quint test` with ITF traces → graphviz-WASM dot →
resvg PNG, bounded at 1 MiB (`ensure_png`). The PNG rides the approval
question as a data URI on the terminal-browser page; the TUI modal cannot
show images, so spec review needs the browser. The pinned npm toolchain
(`@informalsystems/quint@0.33.0`, `@viz-js/viz@3.31.0`, `@resvg/resvg-js@2.6.2`)
resolves through `EHT_QUINT_TOOLS`, `$XDG_DATA_HOME/eht/quint-tools`, or a
cruise install of the same pins.

Alloy has no quint-style state diagram: its review artifact is the verified
source itself, inlined into the approval page (truncated at 8 KiB).
Verification runs every declared `run`/`check` command with the pinned
Alloy 6.2.0 jar (SHA-256 pinned, downloaded once through the system curl);
`run` must be satisfiable, `check` must have no counterexample.

Process supervision, the self-containment scan, the PNG bound, and the Alloy
jar pinning are ported from smartcrabai/cruise (Apache-2.0); see NOTICE.
