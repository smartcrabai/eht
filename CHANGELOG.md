# Changelog

## 0.4.0 - 2026-12-24

### State files move out of the workspace

eht no longer creates or writes anything in `<workspace>/.eht`, so opening a repository never pollutes it. The session index, skill-run state and workflow journals now live under `$XDG_STATE_HOME/eht/workspaces/<slug>-<hash8>/` (default `~/.local/state/eht/...`), and saving a workflow from the `/workflows` view writes `~/.config/eht/workflows/`.

- **Breaking: nothing is migrated.** Sessions and runs stored in an existing `.eht` directory are not picked up; the workspace starts with one fresh session. You can delete old `.eht` directories yourself.
- `.eht/config.yaml`, `.eht/workflows/` and `.eht/plugins/` are still read when present — they remain the way to share project settings, workflows and plugins — but eht only reads them and never writes them.

### Model fallback

With `models.fallback`, a turn that fails because of a rate or usage limit, overload, a network error, a missing model or a refused request continues on the next model in the list. Without it, eht behaves as before.

```yaml
models:
  default: claude-opus-4-5
  fallback: [gpt-5.5]   # tried in order
```

- **List models from another provider.** jcode (not 0.88.0) holds a rate-limited provider for some minutes and fails all of its models, so a second model from the same company does not help then.
- **eht asks before continuing once the turn has done something.** If the turn has already shown text or run a tool, eht does not switch by itself, so that no tool runs twice without you.
- **It does not switch when your paid balance runs out** (`insufficient_quota`).
- It does not switch on a login failure either; eht tells you to run `eht login`.
- A model that failed rests for 30 minutes. Plan Mode and the model list of a running turn are kept.

### Workflows

- Agents that were stopped or failed run again on resume instead of returning `null`.
- An edited script, or a second run of it, no longer gets stale answers for the changed calls and the parallel agents after them. **Journals written by earlier versions are not replayed**; those agents run once more.
- Pausing also stops agents that are waiting for a free slot.
- Replayed agents no longer count as run or against the limit of 1000 calls.

### Questions, approvals and skill runs

- A workflow, plan or spec approval left unanswered for more than 110 seconds stays open instead of counting as rejected.
- A question the model stopped waiting for is closed with its turn, so it no longer makes later questions fail.
- A question that arrives just after Esc is not opened, so the interrupt no longer times out.
- In a skill run, a `done` that fails the completion checks now overrides an earlier accepted `done` of the same turn.
- A completion check with a large output (about 64 KiB on Linux) no longer hangs until the 10 minute timeout and fails.
