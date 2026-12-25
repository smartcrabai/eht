# Import of the 0.4.0 session index

**Status: Accepted.** Amends ADR-0028, which migrated nothing.

eht 0.4.0 listed a workspace's sessions in `<workspace>/.eht/sessions.json`.
The conversations are jcode sessions and survive the upgrade; only the list
would be lost. So opening a Workspace that has this file merges it into the new
index (ADR-0028), once. The workspace is only read.

## The file is hostile input

`.eht` lies in the repository, so anyone can plant it.

- It is read only after folder trust (ADR-0029) passed, whether or not that
  asked anything. No further prompt exists.
- It is refused when `.eht` or the file is a symlink or belongs to another user,
  or when git tracks the file, or `.eht` itself as an index entry (a symlink or
  a submodule). Only what the import reads counts: a tracked
  `.eht/config.yaml` or `.eht/workflows/`, the documented way to share settings,
  does not refuse it.
- It only proposes ids. An id is accepted if it is `[A-Za-z0-9_-]`, at most 128
  long and jcode's record of it names this folder, compared as canonical paths.
  The record is `sessions/<id>.json` in jcode's home, where a later line of
  `<id>.journal.jsonl` replaces the working directory. The SDK is not used for
  this: its session list leaves archived sessions out and finds the working
  directory by a text search that the input of a tool call can satisfy. Only
  metadata is read from a record; ADR-0001 still holds for its content.
- Besides the native id, only the EHT id (if it is a UUID that is free) and the
  creation time are taken. Workspace path, Provider, model, effort and status
  are set by EHT. The file is at most 4 MiB and 10,000 entries.

## Telling whether git tracks it

git is run so that nothing the repository configures can run: `GIT_DIR` is an
empty one that EHT makes, the environment is cleared, and the system and global
config are off. `git ls-files` therefore reads no config, hook, attribute filter
or fsmonitor of the repository, only its index file, named by `GIT_INDEX_FILE`.
The `git` executable is the first one in an absolute `PATH` entry outside the
repository. The full path of each entry is compared with the file, and with
`.eht`, by device and inode, so a file system that ignores case does not hide an
entry spelled differently. The innermost repository around a path decides: a
nested repository or submodule, or a linked worktree with its own index. That
`.eht` is an entry is asked of the repository around the folder. A repository whose index
git cannot read this way (split index, sparse index, SHA-256 objects, a broken
`.git`) counts as unknown, and nothing is imported.

## State

`import-0.4.0.json` in the workspace's state directory records `inProgress`,
`done` or `refused` with the reason; no file means not imported. `done` is
final. Anything else is tried again at the next open, and a reason is shown only
when it differs from the recorded one. An id that jcode does not know, or that
belongs elsewhere, is dropped; a record that exists and cannot be read keeps the
import open.

One lock file (`sessions.lock`) covers the import and every replacement of the
index. The index is replaced by a rename before `done` is recorded, so running
again after a crash repairs it, and entries are matched by native id. Saving the
index also keeps the entries that another process added.

`tests/formal/trust.qnt` models these states: nothing is read before trust,
nothing is imported from a refused source, no conversation is listed twice and
`done` is final.

## Limits

- With a `JCODE_API_SOCKET` that forwards to another computer, the records are
  not here: its sessions are dropped, or the import stays open when this
  computer has no jcode session data.
- The record format is jcode's own, read as of jcode-sdk 1.10.1.
- Someone who can write into the folder while eht reads it can swap files between
  the checks and the read. They still only propose ids of this folder.
