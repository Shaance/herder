# Herder domain invariants

## Locking

- Acquisition order when combined: writer slot -> `claude-worker.lock` ->
  `run.lock` (never invert; protected verification releases the slot early).
- `claude-launch.lock` serializes simultaneous `claude --bg` launches; release
  holds the lifecycle lock through exit, never `run.lock`.

## Stop and signaling

- Signal the recorded PGID only after the start-time check matches; a changed
  start time refuses the stop.
- Stop window is 2s with KILL escalation at deadline - 500ms; post-escalation
  observation keeps a >= 1s budget so a slow `kill_stop_descendants` cannot
  starve exit confirmation into `Unknown`.

## Persistence and cleanup

- `run.json` publishes atomically (temp + rename); failed persists roll back.
- Worktree removal is retryable: a locked worktree fails and stays intact; the
  staging guard removes only what it created.

## Usage accounting

- Parsing is fail-closed: missing baselines or inconsistent totals are errors.
- Totals use checked arithmetic; `cache_read + cache_write <= input` per attempt.

## Threat model

Herder is a single-UID local CLI: a person runs it against a git checkout they own,
so there is no privilege boundary between the caller and the state directory.

Always blocking, P0/P1:

- untrusted repo content executing code: git hooks, `filter.clean`/`smudge`,
  merge drivers, or `core.fsmonitor` from a repo the operator did not write;
- checkout mutation outside a managed worktree, including a verify command or
  cleanup that writes into the user's own tree;
- silent process leaks (a worker, its PGID, or its descendants surviving stop)
  and silent data loss (deleting artifacts a retained run still reads back);
- symlink traversal across a guarded state boundary: `out*`, session stores,
  lock files or receipts reached through a link the pass did not create.

Backlog, accepted:

- a same-UID attacker who already owns `$HOME` or the herder state directory.
  Nothing herder checks can tell that actor apart from the operator, so a
  finding needs a repo-controlled boundary crossing to be blocking.

## Platform parity

- `#[cfg(target_os = "macos")]` code in `src/cli.rs`, `src/handlers.rs`,
  `src/claude/release.rs`, `tests/cli.rs` must compile on macOS; CI `macos-check`
  is non-blocking, so verify before tagging a release.

## Formal model sync

- `formal/run_lifecycle.tla` and the verify-herder `SKILL.md` cite
  `src/<file>.rs:<line>` ranges for `verified_paths`. After editing `src/guard.rs`,
  `src/writer_slot.rs`, `src/runs.rs` or `src/dispatch.rs`, re-check citations,
  run `./formal/check.sh`, and move `sync_commit` forward after citations match.
