# Changelog

All notable changes to herder are listed here. herder follows [Semantic Versioning](https://semver.org/); before 1.0, a minor version can change behavior that scripts depend on.

## Unreleased

- Managed worktrees are now created and removed with repo-configured Git code disabled: `core.hooksPath=/dev/null`, the `post-checkout`, `post-index-change` and `reference-transaction` hooks, `core.fsmonitor` and `submodule.recurse` are off, and each configured `filter.<name>` checkout driver is replaced on create by an empty non-required command, so a source repo's `post-checkout` hook or `smudge`/`process` filter never runs before a worker starts.
- `herder --json status`, `ls` and `wait` now attach an additive `failure` object to terminal `failed`/`stopped` observations (including runs whose launch failed and busy-lock snapshots of recorded terminal runs), and derive `rate_limited` and `retry_after_seconds` from it so the fields can never disagree. `failure` carries `class` (`rate_limited`, `provider_error`, `timeout`, `terminated`, `usage_error`, `process_died`, `launch_failed`, `unknown`), `retryable` (true only for a rate limit or a `provider_error` with HTTP 500/502/503/504), an optional `http_status` parsed from the rightmost strict phrase (`http status NNN`, `status code NNN`, `http NNN`) on the newest matching line, where only HTTP error codes 400 to 599 count (never a bare number, a longer number or a success code), an optional `retry_after_seconds`, and a single-line `summary` capped at 200 characters with ANSI and control characters stripped. Evidence comes only from the current attempt's `out{suffix}/export.json` and the 64 KiB tail of `stderr{suffix}.log` (multi-MB event streams are never scanned), and the stderr summary skips Vibe's macOS Keychain boilerplate and the rate-limit wait hints. `terminated`, `usage_error`, `timeout` and `launch_failed` failures are never `retryable`, and an explicit terminal outcome (`terminated`, `turn_limit`/`token_limit`/`price_limit`/`length`, `deadline`/`time_limit`, `usage_error`/`config_error`) or a recorded `herder stop` intent wins over any earlier rate-limit or HTTP error line, so a stopped or timed-out run is never reclassified as retryable; non-terminal observations stay byte-identical.
- Vibe usage recovery for stopped runs: when an attempt's `out{suffix}/export.json` has `"usage": null` or is missing, Herder reads the Vibe unified session store recorded in `vibe-session-save-dir`. It first matches the attempt's own `turnId` (from `events{suffix}.jsonl`) against the last `session_usage_updated` event in `unified/<session-id>/target/session.events.*.jsonl` (`source: vibe_session_events`), and otherwise falls back to `meta.json` `token_usage` passed through the per-attempt delta (`source: vibe_session_meta`), failing closed with `missing_prior_attempt_baseline` on attempt > 1 without a clean baseline because `meta.json` is session-cumulative. `child_sessions` marks `excludes_subagent_usage`; `cost_usd` is always omitted (never estimate USD); a clean `terminated` export leaves `unknown_reason` unset while a missing export keeps `partial_session_meta`; the legacy `vibe_checkpoint` fallback still answers for pre-unified layouts.
- `herder status --tail N` now adds structured `tail.events` and `tail.hooks_hidden` alongside the unchanged `tail.lines`, parsed from full JSONL lines in the newest 2 MiB of the stream before the 500-character line truncation. Raw `lines` still come from the full stream, so `--tail 1000` on a 4 MB log returns all 1,000 lines and `--tail 1` on a single line longer than 2 MiB returns that capped line. Each `TailEvent` carries an optional RFC 3339 `ts`, a `kind` (`tool`, `think`, `message`, `todo`, `error`, `lifecycle`), a short `name`, a single-line `summary` (about 240 characters), and optional `detail` (<=2048 characters), `status` and `duration_ms`. Vibe hook checkpoints and notices are counted in `hooks_hidden` and never emitted in `events`, instead of crowding out the last real tool calls; Vibe `effect`/`reasoning`/`message`, Codex `thread.started`/`turn.*`/`item.*` and Agy `init`/`step_update`/`result` (nested `.result.status`/`.error`/`.response`) events decode cleanly, with unrecognized shapes kept as `lifecycle` rows. A missing stream or a Claude run with no herder-recorded stream emits the same `path`/`lines`/`events`/`hooks_hidden`/`message` shape with empty lists and a zero count. `herder status --json` progress now reports a Vibe unified stream's `effect` as its short tool name (for example `bash`, `read_file`, `edit`), `reasoning` as `thinking`, and skips hook `checkpoint`/`notice` lines when choosing the latest meaningful `progress.kind`.
- `herder gc` reclaims disk space from settled runs and unreferenced Vibe session stores (`--older-than <duration>`, default `7d`; `--keep <N>`, default `50`; `--prune-runs`, `--dry-run`, `--force`). Default compaction removes only non-essential artifacts (`out*/session/` of attempts whose usage settled, `stderr*.log` of finished runs, a `brief.md` holding the same bytes as `input.md`, and unreferenced `vibe-sessions/unified/<id>` stores) while keeping `run.json`, `input*.md`, `events*.jsonl`, `out*/export.json`, and `final.md` intact so `status`, `resume --request-id`, and usage accounting stay working. Compact never deletes a retained run's `vibe-sessions/unified/<session-id>` store, so `herder resume` keeps working; the sweep that removes such a store runs only once no retained run owns it (after `--prune-runs` or an external deletion), and `stderr*.log` survives on failed and stopped runs so stderr-derived rate-limit and DIED diagnostics stay readable. `--prune-runs` renames each eligible run directory out of `runs/` in one step and then deletes it, along with its orphaned dispatch receipt. Starting, running and blocked workers, unknown observations, active managed worktrees, pending Claude trust entries, and runs still referenced by a writer slot or goal link are skipped, and active locks are never touched, even under `--force`; `--force` only waives the orphan age floor for unreferenced session stores and vanished receipts. `--dry-run` observes runs passively and probes existing locks, so its counts match the pass that follows it.
- `herder --json status`, `ls`, and `wait` now emit additive `rate_limited` and bounded `retry_after_seconds` (`1..=300`) fields on terminal `Failed`/`Stopped` observations, including a run whose launch failed, when the current attempt's `out{suffix}/export.json` or `stderr{suffix}.log` tail contains explicit rate-limit evidence (`rate_limit_exceeded`, `rate limit exceeded`, `too many requests`, or `HTTP 429` / `HTTP status 429` / `status code 429` at a non-digit boundary, so `HTTP status 4290` never matches and a bare `429` never does); non-rate-limited output stays byte-identical.
- `herder dispatch --worktree` on a Claude arm now inherits Claude Code trust by default: when the canonical `--repo` already has `hasTrustDialogAccepted: true` in the same profile's `.claude.json` (`$HOME/.claude.json` for the default profile, `<profile>/.claude.json` when a profile is set), Herder seeds only `{"hasTrustDialogAccepted": true}` for the managed worktree path under `$HERDER_STATE_DIR/worktrees/`, preserving every other key and the file mode, under an advisory `claude-trust.lock` with atomic temp-file writes and a changed-file retry. Seeding fails closed (untrusted source repo, explicit refusal, missing or malformed store, or a path outside the managed worktrees directory seeds nothing and never creates a store), and `--no-inherit-trust` opts out. The trust store is recorded as `claude_trust_file` on the run's worktree record in `run.json` before `.claude.json` is mutated (older records without the field decode identically and re-serialize without it); `herder clean` and launch-failure rollback revoke exactly the seeded worktree key and never any other project entry. A managed-worktree trust failure's remediation now names the source repo instead of the deleted worktree directory.

## 0.15.0 (2026-12-28)

- `run.json` gains `attempt_usage`: per-attempt token usage and the empirically observed effective model, extracted from executor artifacts when an observation holding the run lock settles a terminal state (read-only snapshots never write it). `input_tokens` is always total input tokens inclusive of `cache_read_tokens` and `cache_write_tokens`, `source` names the artifact read (`vibe_export`, `vibe_checkpoint`, `codex_events`, `codex_rollout`, `claude_cost_state`, `claude_transcript`, `agy_events`, `unavailable`), and a non-null `unknown_reason` marks missing or partial usage so downstream budgets fail closed; `effective_model` is only ever an observed model id, never the requested `run.model`. Records without the field decode unchanged and re-serialize without it, and human `herder status` prints a compact usage line for the current attempt.
- `herder resume` no longer passes `--model` to Vibe (Vibe 3.2.9 exits 1 with "--model only applies to a new session"); other executors still receive it. The vendored `status_vibe.sh` now tolerates `null` config/usage exports (`usage_error`/`config_error`) instead of aborting jq with "Cannot index null with null".
- `herder --json wait` now always emits `data.timed_out` and `data.runs[].attempt`, with or without `--repo`; unscoped waits previously omitted both.
- `herder verify` accepts `--timeout <SECONDS>` (conflicts with `--accept-with`): the deadline bounds scope checks and check commands; each check command runs in its own process group with captured stdio, a check command that reaches the deadline receives SIGTERM, a two-second grace and then SIGKILL, and background grandchildren are reaped when any check command exits (scope git calls stay bounded by the deadline but are killed outright). External SIGTERM or SIGINT during a check command terminates its process group before Herder exits, and a command that finishes after the deadline no longer counts as passed. A timed-out standalone verify still saves its failed verdict under a fresh lock and exits 1, recording commands that would start after the deadline as skipped with no exit code so later implicit reuse keeps the full command list. `herder --json verify` now also emits top-level `data.verification` (the saved verdict with its checks, timestamp and attempt) and `data.changed_files` (the sorted, verbatim checkout changes the scope audit found).
- `herder --json status` now emits `data.progress` with the observed attempt's `attempt`, `kind` and, when available, `updated_at`, `age_seconds` and `cause`.

## 0.14.0 (2026-12-26)

- `herder dispatch`, `herder handoff`, and `herder resume` now gate `claude` arms on isolated checkouts behind an allow-list and pin the approved gateway at launch: the agent-report config gains an optional `claudeGateways` array, and a `claude` arm is refused with the existing `isolated_repo` outcome unless it carries no native extra arguments after `--` and its designated gateway (the process env `ANTHROPIC_BASE_URL` when set, otherwise the profile settings' `env.ANTHROPIC_BASE_URL` string) is listed in `claudeGateways` (compared after trimming whitespace and removing one trailing `/`; a set but empty, whitespace-only or non-UTF-8 value refuses). An admitted arm is pinned to that gateway through herder's own `--settings` env and a scrubbed child environment, and the pin is recorded as `claude_gateway` in `run.json`; resume on an isolated checkout requires the recorded pin to still be listed. Upgrading refuses previously working gatewayed `claude` arms until the config lists their gateway. A `claude` run dispatched on an isolated checkout before this release has no recorded pin and cannot be resumed; start a fresh dispatch. The config must be a JSON object, and a `claudeGateways` entry that is empty after normalization is a config error naming the file. Without a config the guard stays inert, and `vibe`, `codex`, and checkouts the config does not isolate are unchanged.

## 0.13.1 (2026-12-17)

- `herder dispatch`, `herder handoff`, and `herder resume` refuse executors that must stay off isolated checkouts: when the agent-report config (`REPORT_CONFIG`, `$XDG_CONFIG_HOME/agent-report/config.json` or `~/.config/agent-report/config.json`) lists the checkout's path or a normalized Git remote, `agy` arms and `claude` arms without an `ANTHROPIC_BASE_URL` gateway are denied with the JSON outcome `isolated_repo` before anything is staged or launched, and `herder-mcp` surfaces the `isolated_repo` outcome directly. `vibe`, `codex`, and gatewayed `claude` arms never read the config on their own, and without a config dispatch is unchanged.

## 0.13.0 (2026-12-16)

- `herder dispatch` now accepts repeatable `--arm <executor>:<model>[@<effort>]` specifications for heterogeneous multi-model and cross-executor matrices, and maps `--effort` (`off..max`) natively to Vibe's `--thinking` flag.
- `herder dispatch --worktree [from-head]` runs each worker in a fresh detached Git worktree under `$HERDER_STATE_DIR/worktrees/<id>` pinned to one shared commit SHA, enabling isolated multi-arm direct-mode swarms. `herder clean <run>` removes settled managed worktrees while keeping `run.json` and reports.
- `herder verify` (and checked `dispatch`) now accept repeatable `--ignore-glob` and `--no-default-ignores`, ignoring untracked `__pycache__`, `.pytest_cache`, and `.DS_Store` artifacts by default while never ignoring tracked changes or deletions, and inject `PYTHONDONTWRITEBYTECODE=1` into verify checks and worker launches.
- `herder resume` now supports `--time-limit`, `--effort` (Codex), and `--override-extra` with per-executor validation and `--request-id` override replay protection. `herder wait` adds `--soft-deadline`, `--wrap-up`, and `--wrap-up-grace` to stop timed-out workers and run a bounded synthesis turn before hard stop. `herder ls` and `herder status` display the active attempt's effective effort.
- Updated vendored Vibe and Codex adapter scripts to isolate headless Vibe session logs under `$HERDER_STATE_DIR/vibe-sessions`, pass `--trust` for explicit `--repo` checkouts, verify effective thinking against the recorded requested level, keep settled `final.md` mtimes stable, surface `Blocked:` lines, pass `-c approval_policy="never"` for non-interactive `codex exec`, and fall back to embedded `agy-review` scripts when `HERDER_SKILLS_DIR` omits them.
- `herder-mcp` now supports bounded multi-repo and multi-executor delegation through `--allow-root`, `--executor`, `--allow-executor`, `--allow-model`, and `--allow-any-model` while preserving v0.12.0 CLI flags, host-owned write gates, worktree run observation parity, and executable checks on `--herder`.

## 0.12.0 (2026-12-13)

- `herder ls` now shows verification results by attempt in the terminal and JSON. `status` identifies the earlier report during a pending resume, so a previous pass stays with its attempt. Protected runs count only host acceptance.
- New runs remember their dispatch mode. After a `--mode review` run with no paths, `herder verify <run>` checks for edits without requiring `--path`. Direct runs and older records still need paths.
- `herder verify` rejects pending launches and resumes until Herder saves the worker identity. If that write fails, checks stay blocked and the previous verdict stays with its attempt.

## 0.11.1 (2026-12-12)

- Verification now catches changes outside the allowed paths even when Git shows a clean checkout. These include restoring a file over an existing edit, deleting an untracked draft and committing a pre-existing edit. Use `dispatch --check` without paths for read-only reviews.
- The scope report lists untouched drafts only under `Pre-existing and unchanged`.
- A state directory or doctor skills path that is not valid UTF-8 now fails with an operational error (exit 1) instead of crashing human or JSON output.
- The MCP `verify` tool reports a protocol error instead of a pass when the CLI's verified reply lacks a verdict.
- Observing or stopping a Claude run no longer fails after its repository or worktree directory has been deleted.

## 0.11.0 (2026-12-04)

- Verification fails when a work order has authorized paths and there is no checkout change since dispatch, even if the configured checks would pass.

## 0.10.0 (2026-12-02)

- Antigravity workers use the credentials configured in Antigravity, including a saved Google sign-in. Run `agy` interactively once to sign in before dispatching headless workers.
- Track the next assignment, its owner and attempt-specific progress with `herder work`. Agents can read the same checkout-scoped view through the `work_status` MCP tool.

## 0.9.0 (2026-12-01)

- Release a finished Claude worker after its report is safely saved and Claude confirms the job is idle without pending work. The recorded session can still be resumed and verified. An optional macOS LaunchAgent checks every five minutes for eligible workers that have been idle more than an hour under memory pressure.

## 0.8.0 (2026-11-28)

- Add `agy` as a CLI executor for Antigravity direct and plan-mode review runs in Gemini API-key mode.
- `herder stop` also stops commands started by Vibe, Codex, and agy workers. After a grace period, surviving commands receive KILL while the worker receives TERM only. Herder reports `stopped` once the worker and recorded survivors are gone. Repeating stop signals survivors again, and a failed process listing reports `unknown`.
- Updated crates.io keywords and categories and the Homebrew description so searches for Claude Code, Codex, MCP, or code review can find herder.
- The skill says to run dispatch in the host's background mode, never with a shell `&` or `nohup`. A non-interactive shell starts `&` children with SIGINT ignored, so the worker and every `--check` command can inherit it, and tests that need Ctrl-C fail. It also says to give the host command a time limit above `herder wait --timeout`.

## 0.7.0 (2026-11-28)

- Dispatch stages exactly the brief bytes it linted. Editing or deleting the brief during a dispatch no longer changes or fails later models of a review. Only a regular, nonempty brief file is read; anything else goes to the linter unread, as before. Custom brief linters receive a private snapshot path outside the checkout and the state directory. On keyed dispatches and handoffs, a lint failure is now reported before staging or Git errors.
- Dispatch and `herder verify` refuse a Git path that is not valid UTF-8 instead of handling it under a lossy spelling: dispatch stops before staging and verify fails the scope check, naming the path. This is reported before checkout pins and protected dispatch's clean-checkout check.
- CLI JSON adds `observed_attempt` beside `observation` on single-run replies and readable `ls` rows. herder-mcp now reads it instead of re-deriving the attempt; install matching versions of Herder and herder-mcp.
- `herder status` no longer accepts, and `herder resume` no longer retries, a Vibe resume whose event stream reports a different session; it reports `unknown` with cause `identity_mismatch`. Before, after the launcher rejected the mismatch, a later status could advance the attempt.
- herder-mcp now relays the CLI's reason when protected verification returns `superseded`, such as another work order taking the checkout, instead of always saying the attempt changed.
- `herder verify` no longer passes scope when a worker changes what is staged for a file that was already dirty and outside its paths, for example by staging its own version and restoring the working copy, or by unstaging the user's edit. Dispatch records each dirty path's staged state relative to `HEAD` as `dispatch_staged` in `run.json` and the run JSON, for dirty checkouts only. A rebase that restores the file's contents and staged state still passes `verify --baseline`. Runs dispatched by older versions keep the content-only check.
- `herder verify` without `--check` now reuses a user check even when its command text matches a built-in label such as `collect_evidence.sh`; before, the check was dropped and reuse could fall back to an older verification. Records written before the collector row existed keep the old ambiguity for a command in that position.

## 0.6.1 (2026-11-27)

- Interactive `herder wait` now supports terminal restoration for a confirmed Claude worker. The restored wait observes the same recorded worker.
- `herder wait` shows the report path when a running Claude worker saves a readable report. The wait continues tracking the worker.

## 0.6.0 (2026-11-27)

- Terminals that support the Program Resume Protocol (OSC 7577) can reopen a foreground `herder wait` for one Codex or Vibe run after a restart. The monitor reconnects to the original run, even if you started the wait by name or changed your working directory. Rex users can opt in with a trust rule.
- Use `herder wait --run-dir PATH` to open a monitor for an exact run directory. It uses Herder's embedded status scripts and works independently of the current state-directory setting.
- When a terminal starts Herder without `jq` on its `PATH`, the bundled status checks preserve the saved report and explain the missing dependency.

## 0.5.0 (2026-11-27)

- Inspect the registered worktree, worker model, effort and write settings with MCP `checkout` before spending worker quota. Use `wait` for up to 30 seconds at a time and reopen a report by run ID. The CLI exposes the same checkout through `herder context` and supports repository-scoped observations with `--repo`.
- Pin a review to its intended worktree and retry a dispatch with the same `request_id` to recover the original run ID.
- Opt in to MCP implementation in a dedicated clean worktree. The operator chooses the path prefixes to audit and the executable that checks the result. `verify` records the worker state, Git path audit and acceptance result for the run.
- The optional Herder skill explains when to use MCP or the CLI. The setup guide covers personal and team installation and shows how to share a run between Claude Code, Codex and the CLI.
- MCP clients now see the companion's name and package version when they connect.

## 0.4.0 (2026-11-26)

### Added

- **Local MCP reviews.** Claude Code and Codex can commission a read-only review and share its recorded status or report through `herder-mcp`.
- **Homebrew install.** `brew install shaance/tap/herder` installs both signed, notarized universal executables from one archive. Each release tag updates the tap.
- **Separate crates.io installs.** `cargo install --locked herder` installs the CLI on its own. Install `herder-mcp` separately for the MCP tools.

## 0.3.0 (2026-11-25)

### Added

- **`herder wait` reports the last available progress when it times out.** Human diagnostics go to stderr and JSON adds per-run progress for unsettled attempts.
- **`herder dispatch --check` waits for one worker to finish and verifies its dispatched attempt.** The coordinator supplies the commands at launch, and `--check-timeout` bounds post-launch supervision and verification.

- **`--effort <LEVEL>` on `dispatch` and `handoff`** sets reasoning effort for Codex and Claude runs (`low`, `medium`, `high`, `xhigh`, `max`, `ultra`). Codex receives it on every launch and resume; Claude receives it at launch and keeps it on resume. Vibe rejects the flag with exit 2, and so does a dispatch that also sets native effort after `--`. The level is saved as `requested_effort` in `run.json` and shown by `status` and `ls`.

### Changed

- **New Claude runs capture the report from the last reply.** Only the repository needs to be trusted. Claude runs recorded by earlier versions resume without a report: their saved options lack the hook, and the resume prompt no longer names a report file. Dispatch them afresh instead of resuming.
- **Codex review runs are read-only.** `--mode review` on a Codex dispatch or handoff saves `--sandbox read-only` with the executor arguments and replays it on every resume. Arguments that would widen the sandbox (`--sandbox` or `sandbox_mode` with another value, bypass or auto-approve flags) exit 2 before a run is recorded. Review runs recorded by earlier versions without a saved sandbox flag resume with the launcher's default sandbox.
- **`herder ls` has an `EFFORT` column** after `MODEL`, and piped run rows end with an effort field (`-` when unset). Scripts that split piped `ls` rows by position need updating.

### Fixed

- Codex resumes check the worker's `thread.started` event before accepting its thread identity.
- Claude dispatch and status still identify the session when `claude agents` prints warnings to stderr.
- Claude sessions that are just starting now show as running, so `herder wait` no longer exits early with a blocked result. Unrecognised idle states report as unknown.
- The skill's background recipe now attempts the report and returns `herder wait`'s exit status.
- The skill and dispatch help no longer claim that `-i` swallows Codex resume arguments.
- While a Codex resume waits for its thread to open, `resume`, `ls` and `status` show the new attempt number beside its state instead of the previous attempt's.
- A resumed Codex worker records its own PID before it starts, so a launcher killed right after starting it can no longer leave a live worker unrecorded for a later resume to duplicate.

## 0.2.0 (2026-11-18)

### Changed

- **`herder wait` exits 1 when a run did not finish.** It exits 0 only when every run that satisfied the wait is `finished`. A failed, stopped or blocked run now exits 1, as a timeout already did, so `herder wait X && next` stops after a failure. Scripts that relied on exit 0 for any settled run need updating.
- **`herder verify` reuses earlier checks.** Without `--check`, verify reruns the commands from this run's latest verification. If the run has none, it takes them from the most recent run with the same goal and repository. Human output names the run the checks came from. An explicit `--check` still wins.
- **Parallel Claude dispatches start one at a time.** Claude Code 2.1.327 can kill one of two `claude --bg` sessions started at the same moment. herder now holds a lock from launch until the session has started, so a second dispatch waits about a second. This is a workaround for the Claude bug and will be removed once it is fixed.
- The verify scope row reads `scope  failed` instead of `scope  baseline scope  failed`.

### Fixed

- **Resuming a Claude run right after it finished** always failed with "Claude resume created a copy". herder now waits for the stopped Claude process to exit before resuming.
- **Executor queries timed out under load.** The deadline is now 10 seconds instead of 2, which also stops `status` reporting `unknown` and Claude launches failing on a busy machine.
- `dispatch --pane` on a deferred Vibe or Codex launch opens the wait pane instead of failing with "pane requires native identity".
- The Claude trust remediation is only shown for Claude runs.
- `status` reads the event stream from the directory it loaded the run from, so a moved `HERDER_STATE_DIR` keeps working.
- `doctor` with a non-UTF-8 `--profile` reports an error with exit 1 instead of panicking.
- The brief lint no longer rejects read-only review briefs that mention new types or fields.

### Internal

- Domain facts are carried in types across doctor, verify, render, run storage and launch, removing re-checks and unreachable branches. JSON output, human output, exit codes and `run.json` are unchanged, checked against 240 recorded outputs.
- Tests wait on conditions instead of fixed sleeps and pass with three suites running at once.
- Releases publish to crates.io from the release workflow with Trusted Publishing. GitHub Actions moved to v7 and the MSRV check runs on Linux.

## 0.1.0 (2026-11-18)

First public release.
