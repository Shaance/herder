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

## Platform parity

- `#[cfg(target_os = "macos")]` code in `src/cli.rs`, `src/handlers.rs`,
  `src/claude/release.rs`, `tests/cli.rs` must compile on macOS; CI `macos-check`
  is non-blocking, so verify before tagging a release.

## Formal model sync

- `formal/run_lifecycle.tla` and the verify-herder `SKILL.md` cite
  `src/<file>.rs:<line>` ranges for `verified_paths`. After editing `src/guard.rs`,
  `src/writer_slot.rs`, `src/runs.rs` or `src/dispatch.rs`, re-check citations,
  run `./formal/check.sh`, and move `sync_commit` forward after citations match.
