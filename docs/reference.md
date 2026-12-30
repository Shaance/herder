# herder reference

This page describes the CLI's behavior and operational limits. For the run record and implementation design, see [architecture](architecture.md).

## Set up your executor

Install and sign in to the executor CLI on the machine where Herder runs. Run
`herder doctor --executor <id>` to check local tools and adapters. Doctor does
not launch a worker or verify your sign-in. Keep briefs outside the Git checkout
so they do not count as worker changes.

### Executor claude

Install Claude Code (`claude`), sign in, and open it in the target checkout to
approve workspace trust. For a first review, run `herder dispatch --executor
claude --mode review --brief /tmp/review.md --repo .` with a [review brief](#paired-reviews).
Claude relies on the brief's read-only instruction. See [profiles and resume](#claude-identity-profiles-and-resume)
if you use more than one account or want to continue a run.

### Executor codex

Install and sign in to Codex (`codex`). For a first review, follow the
[Codex review walkthrough](../README.md#get-a-read-only-codex-review-from-claude-code)
or run `herder dispatch --executor codex --mode review --brief /tmp/review.md
--repo .` with a [review brief](#paired-reviews). Herder runs Codex reviews in a
read-only sandbox and supports [resuming the recorded session](#resume-retry-and-request-ids).

### Executor vibe

Install Mistral Vibe (`vibe`) and configure your account in Vibe. For a first
review, run `herder dispatch --executor vibe --mode review --brief /tmp/review.md
--repo .` with a [review brief](#paired-reviews). Vibe runs without interactive
approval, so the brief's read-only instruction is the only constraint Herder
adds for reviews. Herder supports [resuming the recorded session](#resume-retry-and-request-ids).

### Executor agy

Install Google's Antigravity CLI (`agy`). To use your Google account, run `agy`
in a terminal and sign in as the same OS user who will run Herder. Antigravity
reuses that sign-in for background runs; you do not need a Gemini API key with
Google sign-in.

Herder skips interactive permission prompts in both direct and review mode.
Reviews use plan mode, which is not a read-only sandbox. `--check true` without
`--path` audits Git-visible changes after the review; it cannot prevent writes.

From the Git checkout you want reviewed:

```sh
brief=$(mktemp "${TMPDIR:-/tmp}/herder-agy-review.XXXXXX")
cat > "$brief" <<'BRIEF'
<task>Review the staged and unstaged diff for regressions and missing tests.</task>
<action_safety>Read only. Do not edit files, commit, or push.</action_safety>
<default_follow_through_policy>Report any blocker instead of changing the checkout.</default_follow_through_policy>
<structured_output_contract>List findings with file and line references, or say none found.</structured_output_contract>
BRIEF
herder dispatch --executor agy --mode review --model gemini-4-neon-high \
  --brief "$brief" --repo . --check true
```

Open the findings with `herder report <run-id>` using the ID from dispatch. If
Antigravity reports an authentication error, reopen `agy` on the worker machine,
sign in, and dispatch again.

Use `--executor agy` with `dispatch` or `handoff`. Pass an Antigravity model slug with `--model` and choose the reasoning level in
the slug. Herder rejects `--effort` and arguments after `--` for `agy`. To
continue an Antigravity run, dispatch a new run with the relevant context in its
brief. `herder resume` does not reopen the agent session. A supported terminal
can still [restore the wait view](#terminal-resume) for the recorded run.

## JSON output and exit codes

Every command accepts `--json` and returns an envelope: `{ "ok": boolean, "data": object|null, "error": string|null }`. Operational findings, including failed launches, verification failures, missing reports and doctor gaps, remain in `data`; invocation errors use `error`. Exit codes are 0 for success, 1 for operational failure and 2 for usage error. No herder command prompts. Use `herder <command> --help` for flags and examples.

Single-run replies (`status`, `report`, `stop`, `resume` and ordinary `verify`) and readable `ls` rows include `observed_attempt`, the attempt the observation belongs to: the pending resume's attempt while one is reserved, otherwise `run.attempt`. It is not stored in `run.json`.

## Run state and unknown causes

A successful status query can report `unknown`; inspect its evidence before acting. Unknown observations include a `cause` in JSON and a `cause: <value>` line in human `herder status` output. The causes are `query_failed`, `identity_mismatch`, `record_disagrees`, `unrecognized_status` and `unconfirmed`; other states omit the cause.

Executor queries time out after ten seconds with `unknown` evidence. Existing reports remain readable. Claude completion requires a terminal executor state. Codex, Vibe, and Antigravity outcomes follow their status script verdicts, so correctness also depends on those scripts. Their evidence includes `stream_age_s`, the seconds since the event stream last changed. For a live Codex run, `running_command:` names a started command that has not completed.

## Run record, storage and locking

State defaults to `~/.local/state/herder`; `HERDER_STATE_DIR` overrides it. Existing state is not moved automatically. `runs/<id>/run.json` owns recorded run facts, and scripts place evidence beside it. `input.md` is herder's brief copy; `final.md`, `final2.md` and so on are attempt reports. The state directory, whether from `HERDER_STATE_DIR`, the default state root or `wait --run-dir`, and the `HERDER_SKILLS_DIR` that `doctor` checks must be valid UTF-8; otherwise herder exits 1 with an error.

`run.json` also carries `attempt_usage`, a per-attempt list recorded when an observation holding the run lock settles a terminal state (`finished`, `failed`, `stopped`) with a confirmed worker identity; read-only snapshots such as `herder work show` never write it. Each entry names the `attempt`, the empirically observed `effective_model` (never the requested `run.model`), `input_tokens` as TOTAL input tokens inclusive of `cache_read_tokens` and `cache_write_tokens` (so `cache_read + cache_write <= input` and `total = input + output` hold for every executor), `output_tokens`, an optional `cost_usd` (non-finite or negative values are dropped), a `source` naming the artifact read (`vibe_export`, `vibe_session_events`, `vibe_session_meta`, `vibe_checkpoint`, `codex_events`, `codex_rollout`, `claude_cost_state`, `claude_transcript`, `agy_events`, `unavailable`), and an `unknown_reason` when usage is missing or partial so downstream budgets fail closed. Extraction fails closed on malformed evidence instead of publishing partial data as complete: unreadable or corrupt JSONL, a `turn.completed` without valid usage counters, or a `cost-state` without a valid `modelUsage` (`malformed_usage_stream`); cache counters exceeding total input or overflowing totals (`inconsistent_usage_totals`); a Codex events stream with a failed or unfinished turn (`incomplete_codex_stream`); and a resumed rollout whose cumulative count never moved past the prior baseline (`no_attempt_usage_in_rollout`). A Vibe export reporting `subagents` keeps the root counters and cost but sets `excludes_subagent_usage`, because root counters exclude subagent consumption and subagent totals cover each child's whole life across resumes. Claude `cost_usd` is the per-attempt delta against prior attempts' recorded costs, omitted when that baseline is missing or the cumulative cost decreases, and a `cost-state` followed by newer usage-bearing assistant messages is stale, so the entry stays on the upgradeable `claude_transcript` tier until the new `cost-state` flushes. Vibe reads `out<N>/export.json`; when that file has `"usage": null` or is missing, it recovers the attempt's tokens from the Vibe unified session store named by `vibe-session-save-dir`, first matching the attempt's `turnId` against `session_usage_updated` events (`vibe_session_events`) and otherwise using `meta.json` `token_usage` through the per-attempt delta (`vibe_session_meta`, failing closed with `missing_prior_attempt_baseline` on attempt > 1 because `meta.json` is session-cumulative), then falling back to the legacy session checkpoint (`vibe_checkpoint`). Vibe recovery keeps `cost_usd` unset, marks `excludes_subagent_usage` when `child_sessions` is non-empty, and leaves `unknown_reason` unset only for a clean `terminated` export (a missing export keeps `partial_session_meta`), Codex sums `events<N>.jsonl` `turn.completed` usage and enriches the model from its rollout file, Claude reads the session transcript's last `cost-state` (falling back to deduplicated assistant messages, upgradeable in place when `cost-state` flushes later), and Agy always reports `executor_does_not_report_usage`. Records written before this field existed decode with an empty list and re-serialize without the key. Human `herder status` prints a compact usage line for the current attempt when an entry exists.

Run writes use temporary files and rename under a per-run `run.lock` advisory lock, including status recovery. Read commands never wait for that lock. While it is busy, they show recorded state and `run busy` evidence without saving. Commands that write the record wait up to two seconds for the lock, and launch gates retain it. Ordinary verification runs checks outside it, then locks, reloads and appends the original attempt's verdict. Protected verification holds it through the host check. Claude dispatch, resume, explicit stop and automatic release also serialize changes to the worker process with a separate per-run lock. During automatic release, `status`, `wait` and `verify` can proceed while `resume` waits for the old process to exit.

Dispatch prepares `.ID.pending/` and publishes the directory only with `run.json`. Interrupted preparation can leave a hidden staging directory, which `ls` ignores. Broken published directories appear as individual errors in `ls` alongside healthy runs.

On a single `dispatch`, supply `--request-id KEY` to make retries reuse the first run ID. Herder stores an immutable receipt in `requests/` before publishing the run or starting the worker. All clients must share the same state directory for this guarantee. If the process stops between reservation and publication, the receipt still identifies the reserved run. Inspect the state directory before deciding whether to issue a fresh work order with a new key.

Scripts are embedded in the binary. Set `HERDER_SKILLS_DIR` to an ai-skills-shaped directory containing `<owner>/scripts/<name>.sh` to override them.

## Names and run IDs

`status`, `report`, `stop`, `resume`, `verify` and `wait` accept a run ID or a unique dispatch `--name`. Existing IDs take precedence. Ambiguous names list their matches. Unknown names list similar names if any exist; otherwise herder suggests `herder ls`. Human dispatch output includes both ID and name.

## Status and tail

For a client bound to one checkout, `herder context --repo PATH --json` returns the canonical configured directory and the Git worktree root, branch, HEAD, and Herder state directory. A linked worktree has its own root even if another worktree points at the same commit. `checkout_state` distinguishes an attached branch, detached HEAD, unborn branch and non-Git directory.

Pass `--repo ROOT` to `status`, `report`, or `wait` to observe an exact run ID in that checkout. An absent or foreign ID returns the same `data.outcome` of `not_found`. Scoped `ls` filters by checkout before observing workers. If a record cannot be attributed, the listing indicates that it may be incomplete.

`herder status <run> --tail <N>` shows the current launch attempt's last N event-stream lines, where N is 1 to 1000. Lines are capped at 500 characters each, and the raw `lines` always come from the full stream, so a multi-MB log still returns every requested line. JSON adds `data.tail` with `lines`, additive structured `events`, and `hooks_hidden`. Each structured event is parsed from the full JSONL line of the newest 2 MiB of the stream before any line truncation, and carries `kind` (`tool`, `think`, `message`, `todo`, `error`, `lifecycle`), a short `name`, a single-line `summary` capped near 240 characters, and optional `ts` (RFC 3339), `detail` (at most 2048 characters), `status` (`running`, `ok`, `error`) and `duration_ms`. Vibe hook checkpoints and notices are counted in `hooks_hidden` and never emitted in `events`, so `hooks_hidden` is the only place they appear; they take no event slots, so the last real tool calls survive the budget. Missing streams and Claude's lack of a herder-recorded stream are explained without changing status or exit codes and emit the same `path`/`lines`/`events`/`hooks_hidden`/`message` shape (with empty `lines`, `events` and a zero `hooks_hidden`).

JSON `status` also adds `data.progress`: the observed attempt's `attempt`, a `kind` such as `turn_started`, `command_started`, `session_opened`, `report_updated`, `executor_reports_working` or `no_progress_observed`, and, when an event stream or report file exists, its `updated_at` timestamp and `age_seconds`, plus an unknown-state `cause` when one applies. For a Vibe unified stream, an `effect` reports its short tool name (for example `bash`, `read_file`, `edit`, or `tool`), `reasoning` reports `thinking`, and hook `checkpoint`/`notice` lines are skipped so the latest meaningful kind wins.

A terminal `failed` or `stopped` observation (including a run whose launch failed) also carries an additive `failure` object with `class` (`rate_limited`, `provider_error`, `timeout`, `terminated`, `usage_error`, `process_died`, `launch_failed`, `unknown`), `retryable` (true only for `rate_limited` or a `provider_error` with HTTP 500/502/503/504), an optional `http_status` parsed from the rightmost strict phrase (`http status NNN`, `status code NNN`, `http NNN`) on the newest matching line where only HTTP error codes 400 to 599 count, so a bare number, a longer number or a success code never classifies, an optional `retry_after_seconds`, and a single-line `summary` capped at 200 characters with ANSI/control characters stripped. Evidence comes only from the current attempt's `out{suffix}/export.json` and the 64 KiB `stderr{suffix}.log` tail; the stderr summary skips Vibe's macOS Keychain boilerplate and the rate-limit wait hints. `rate_limited: true` and the bounded `retry_after_seconds` (`1..=300`) are derived from `failure` and never disagree with it. The hint comes from the newest `retry-after: <seconds>` header or `Limit resets at: YYYY-MM-DD HH:MM:SS UTC` line in the tail; `terminated`, `usage_error`, `timeout` and `launch_failed` failures are never `retryable`, an explicit non-retryable terminal outcome or a recorded `herder stop` intent wins over any earlier rate-limit or HTTP error line in the evidence, and non-terminal observations stay byte-identical.

## Goal work visibility

A goal label and a canonical checkout identify one current assignment. Individual runs keep their own optional step or blocker. The coordinator can move on to a new assignment while other workers report progress on theirs.

```sh
herder work show release --repo .
herder work assign release --repo . --owner coordinator --task 'Verify the installation'
# Dispatch a worker in the same checkout with --goal release.
# Substitute the returned run ID, attempt and assignment revision.
herder work link release --repo . --revision "$revision" --run "$run_id" --attempt "$attempt"
herder work update "$run_id" --repo . --attempt "$attempt" --actor tester --step 'Running the clean install'
herder work update "$run_id" --repo . --attempt "$attempt" --actor tester --blocked 'Waiting for test package' --needs packager
herder work show release --repo . --json
```

Start at revision zero. Use the displayed revision to replace, link, or clear the assignment. Repeating the same link after a lost acknowledgement preserves its first timestamp. After a conflict, read the current task and owner before deciding what to change. `work clear GOAL --repo PATH --revision N` records that the coordinator has cleared the assignment. It preserves the revision and leaves workers under their existing lifecycle owners.

The view suggests a next action. For an assignment without a link, check for the original dispatch receipt before dispatching. Use a stable `--request-id` if the dispatch may be retried. A resumed run keeps its original link pinned to the earlier attempt until the coordinator reconciles the newer attempt. Unknown or unavailable evidence calls for inspection. Step text, its actor, and the person named by `--needs` are supplied by callers. The view distinguishes current, unconfirmed and historical declarations. A declaration has no authority to stop a worker or verify its output.

`ready_to_link_seconds` measures from the assignment declaration to the recorded link. Dispatch may have happened earlier. An open blocker has an observed start; a later step can close the declared interval. When an endpoint is unknown the view leaves the duration unavailable. The view samples executor status on demand within a bounded refresh budget. Quiet or unrefreshed work may still be running. The view keeps the linked attempt first and shows up to 12 detailed rows. It counts omitted terminal and uninspected runs separately. For an unlinked assignment, an uninspected run keeps the suggested action at `inspect`, even if it is an older attempt omitted from a long history. Use `ls --goal GOAL --repo PATH` for full history and ordinary `status`, `report`, and `verify` for detailed inspection or recovery.

## Wait

`herder wait <run>...` polls every five seconds and returns when any run settles; `--all` waits for every listed run. Finished, failed, stopped and blocked count as settled. When the wait condition is met, the command exits 0 if every settled run at return is finished and 1 if any is failed, stopped or blocked. An unknown observation can clear during polling and does not itself end the wait. Without `--all`, a settled run can satisfy the wait while another remains unknown. If the wait condition is not met at timeout, the command exits 1. The default timeout is 3600 seconds. Human output shows state changes; final human and JSON output includes every run's ID, name, state and current report path. JSON always includes `data.timed_out` (whether the wait condition was unmet at return) and `data.runs[].attempt` (the observed launch attempt), with or without `--repo`.

`herder wait --soft-deadline <SECONDS>` enforces a wall-clock deadline instead of only timing out the wait: when the deadline arrives, wait stops a still-running worker. With `--wrap-up`, herder then runs one bounded wrap-up resume turn (not for Antigravity or protected `--accept-with` runs) so the worker harvests partial findings into its report, within `--wrap-up-grace` seconds (default 120) before a hard kill. For a Vibe run whose recorded `--time-limit` fits inside the soft deadline, wait allows the native grace buffer so Vibe can exit on its own `--time-limit` before the stop signal. Setting `--soft-deadline` changes the default `--timeout` to soft-deadline + wrap-up-grace + 15 seconds.

`herder wait --run-dir PATH` observes one exact run. Supply its canonical absolute `STATE_DIR/runs/RUN_ID` path without positional targets or `--repo`. The run directory supplies the store and ID. Codex, Vibe, and Antigravity observations in this mode use the embedded status adapters, regardless of `HERDER_SKILLS_DIR`.

While a Claude worker is running, human `wait` output shows the report path on stderr when a poll finds a readable report for the observed attempt. The wait continues tracking the worker. For a pending resume, this notice can point to the new attempt's report while `herder report` still reads the last accepted attempt.

On timeout, human stderr reports the last available progress for each unsettled attempt. JSON adds `data.runs[].progress` for those runs, with `attempt`, `kind` and, when available, `updated_at`, `age_seconds` or an unknown-state `cause`. A script executor can report `session_opened` when the session or thread opening is the only recorded activity. Timestamps and ages describe the event stream or Claude report file's last modification. Claude can also report that the executor says it is working without a timestamp. Wait omits command contents and event text from these diagnostics. An old or silent stream leaves the executor's current state intact.

### Terminal resume

A foreground, interactive wait for one run can report a restart command to a terminal that supports the [Program Resume Protocol (OSC 7577)](https://www.superlogical.com/rex/docs/build/program-resume). Herder resolves the ID, unique name, or `--run-dir` first. The restart command uses the selected run's canonical directory and starts a fresh wait with the default timeout. The terminal decides whether to replay it.

For Claude, Herder reports after a fresh status check matches a running worker's recorded short ID, full session ID, and checkout under its saved profile. It withdraws the record if that identity becomes invalid or the worker enters a pending resume, and can publish it again after a fresh match to the same worker. The restored terminal needs `claude` on `PATH`. For Codex, Vibe, and Antigravity, reporting uses the embedded status scripts and the restored terminal needs `jq` on `PATH`. An exact-directory wait for a scripted executor reports a missing `jq` before polling.

Reporting applies to human output with the default timeout. Scoped waits, `--all`, multiple runs, and positional waits for a scripted executor using `HERDER_SKILLS_DIR` continue as ordinary waits. Herder clears the record on completion or Ctrl-C and refreshes it when continued in the foreground. A hangup or termination leaves it available to the terminal. Herder keeps the protocol token out of child commands.

## List runs

`herder ls --goal feature-1` lists runs for that goal. In a terminal, `STATE` describes the worker and `VERDICT` shows the last saved check result for the displayed `ATTEMPT`. A finished worker can fail verification. A retry starts `unchecked`. While a resume is pending, `herder status` labels the earlier report and any earlier verdict with their attempt number.

For protected runs, the verdict shows the saved acceptance decision for that attempt. `host pass` requires the host command and the scope audits to pass. `host fail` can mean the scope audit failed before the command ran or after it succeeded. `host unchecked` means there is no acceptance decision yet. An ordinary verification cannot satisfy protected acceptance. Listing runs never starts a check.

In JSON, each readable `ls` row and the `status` reply include `verification` alongside `observed_attempt`. For example, `{"kind":"ordinary","verdict":"fail"}` describes a failed ordinary check. The other kind is `protected`. A verdict of `null` means unchecked.

`ls --json` counts worker states by executor in `data.summary` and results by kind in `data.verification_summary`, for example `{"ordinary":{"fail":1,"unchecked":1}}`. Both tallies follow the list filters and omit unreadable records and zero counts. Piped text keeps its eight tab-separated fields and worker state tally. Use JSON for verification results in scripts.

`EFFORT` follows `MODEL` and shows the requested `--effort` (`run.requested_effort` in JSON). A dash means the flag was omitted.

## Reclaim disk space

`herder gc` reclaims disk space from settled runs and unreferenced Vibe session stores. Duration units are `s`, `m`, `h`, `d` and `w`.

```sh
herder gc --older-than 7d --keep 50 --dry-run
herder gc --older-than 30d --keep 0 --prune-runs
```

A run is eligible only when it is both older than `--older-than` (default `7d`) and outside the newest `--keep` runs (default `50`; `0` disables the floor). The default pass compacts: it removes `out*/session` checkpoints of attempts whose usage has settled, `stderr*.log` of finished runs, a `brief.md` whose bytes match `input.md`, and unreferenced `vibe-sessions/unified/<id>` stores, while keeping `run.json`, `final*.md`, `out*/export.json`, `input*.md`, `launch*.log` and `events*.jsonl`. Compaction never deletes a retained run's `vibe-sessions/unified/<session-id>` store, so `herder resume` keeps working; that store is swept only after no retained run owns it. `stderr*.log` survives on failed and stopped runs, so rate-limit and DIED diagnostics read from it stay available. `--prune-runs` removes whole eligible run directories, renamed out of `runs/` in one step before deletion, and their orphaned dispatch receipts.

Starting, running and blocked workers, unknown observations, active managed worktrees, pending Claude trust entries and runs still named by a writer slot or goal link are never reclaimed, and a held `run.lock` is never overridden. `--force` waives only the age floor for unreferenced session stores and vanished receipts. `--dry-run` observes runs passively and probes existing locks without creating any, so its counts match the pass that follows it. `--json` returns the report in `data` and exits 1 when any run produced an error.

## Dispatch and executor arguments

Prefer briefs outside `--repo`. Dispatch reads the brief once and stages exactly the bytes it linted for every model, so editing or deleting it during a dispatch changes nothing; a custom linter receives a private snapshot path. A brief that is not a regular, nonempty file is passed to the linter unread. A dirty or changed Git path that is not valid UTF-8 stops dispatch, or fails the scope check, naming the path. Files already dirty at dispatch are excluded from verify scope only while their contents and their staged state relative to `HEAD` remain unchanged; runs dispatched by older versions compare contents only. A direct-mode brief requires `<task>`, `<workstream_contract>`, `<implementation_authority>`, `<action_safety>`, `<default_follow_through_policy>`, `<verification_loop>`, `<economy_contract>` and `<structured_output_contract>` blocks. Name authorized paths and rejected alternatives in the brief.

For executors other than `agy`, extra dispatch arguments after `--` go to the executor (a `claude` arm on an isolated checkout refuses them, and resume there needs the run's saved pin still listed; see the isolation paragraph below), including Vibe arguments past its launcher's separator. They are recorded and replayed with `--model` on Vibe and Codex resume. Herder Vibe runs are auto-approve only. Launcher gate exit 3 leaves the launch pending for observation. Herder returns 0 unless immediate Codex resume observation detects an identity conflict, which exits 1.

Dispatch and handoff accept `--effort <LEVEL>`. Codex and Claude accept `low`, `medium`, `high`, `xhigh`, `max` and `ultra`. Vibe accepts `off` through `max`, mapped to its native `--thinking` flag at launch, and rejects `ultra`; Vibe thinking applies to new sessions only, so resume keeps the recorded session's level. The executor determines which levels a model supports. Its configured default applies when both herder's `--effort` and native effort arguments are omitted. With the herder flag omitted, native effort arguments after `--` are forwarded and `requested_effort` remains empty; Vibe then uses the selected model alias's `thinking` setting in `config.toml`. Herder rejects a request that also sets native effort after `--` (`--thinking` for Vibe). Codex receives the requested effort on each launch and resume. Claude receives it at launch and resumes with the saved session options.

Repeat `--arm <executor>:<model>[@<effort>]` to launch a heterogeneous matrix across executors, models and effort levels in one dispatch. Each arm must be distinct, and `--arm` conflicts with `--executor`, `--model` and `--effort`. Multiple arms require `--mode review` or `--worktree`; a handoff continues one conversation, so it accepts at most one arm.

`--worktree [REF]` launches each worker in a fresh detached Git worktree under `$HERDER_STATE_DIR/worktrees/<id>`, pinned to one shared commit: the default `from-head` pins the current HEAD of `--repo`, or pass a commit or branch ref. Creating or removing a managed worktree runs `git` with repo hooks (`core.hooksPath=/dev/null` and the `post-checkout`, `post-index-change` and `reference-transaction` hooks), `core.fsmonitor` and `submodule.recurse` disabled; creating one also replaces every configured `filter.<name>` checkout driver with an empty, non-required command, so a source repo's configured code never runs before a worker starts. This enables isolated multi-arm direct-mode dispatches. `herder clean <run>` removes a settled run's managed worktree while preserving `run.json`, events and `final*.md` reports; it refuses active or unconfirmed runs. `--worktree` cannot be combined with `--accept-with`.

For Claude arms, a managed `--worktree` inherits trust by default: when the canonical `--repo` already has `hasTrustDialogAccepted: true` in the same profile's `.claude.json` (`$HOME/.claude.json` for the default profile, `<profile>/.claude.json` otherwise), Herder seeds only `{"hasTrustDialogAccepted": true}` for the worktree path, preserving every other key and the file mode, and records the store as `claude_trust_file` in `run.json` before touching it. Seeding fails closed: an untrusted source repo, an explicit refusal, a missing or malformed store, or a worktree outside `$HERDER_STATE_DIR/worktrees/` seeds nothing, and `--no-inherit-trust` (Claude arms with `--worktree` only) opts out entirely. `herder clean` and launch-failure rollback revoke exactly the seeded worktree key and never any other project entry.

`--time-limit <SECONDS>` records a per-attempt wall-clock limit. Vibe receives it as its native `--time-limit`; other executors ignore it at launch. Pass `--soft-deadline` to `herder wait` to enforce wall-clock deadlines on all executors: wait then stops the worker at the deadline and, for Vibe runs whose recorded limit fits inside the soft deadline, coordinates the native grace buffer so Vibe can exit on its own limit before the stop signal.

Before staging anything, dispatch, handoff, and resume check the agent-report isolation config (`REPORT_CONFIG`, else `$XDG_CONFIG_HOME/agent-report/config.json`, else `~/.config/agent-report/config.json`; absent means no check; the config must be a JSON object). When the checkout lies under a `localPaths` entry or one of its configured Git remote URLs matches a `localRemotes` fragment, `agy` arms are refused with the JSON outcome `isolated_repo` naming the `executor` and the `matched` path or remote fragment, and a `claude` arm is refused unless it carries no native extra arguments after `--` and its designated gateway — the process env `ANTHROPIC_BASE_URL` when set, otherwise the profile settings' `env.ANTHROPIC_BASE_URL` string — is listed in the config's optional `claudeGateways` array (compared after trimming whitespace and removing one trailing `/` from both sides; a set but empty, whitespace-only or non-UTF-8 value refuses). An admitted `claude` arm is pinned to that gateway: herder's own `--settings` gains an `env` object that sets `ANTHROPIC_BASE_URL` to the pin and each of `CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_USE_VERTEX`, `CLAUDE_CODE_USE_FOUNDRY`, `CLAUDE_CODE_USE_ANTHROPIC_AWS`, `CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD`, `CLAUDE_CODE_USE_MANTLE`, `CLAUDE_CODE_USE_GATEWAY`, `ANTHROPIC_UNIX_SOCKET` and `CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST` to `""`, and the child environment drops those nine names and sets `ANTHROPIC_BASE_URL` to the pin, on resume invocations too (resume passes no launch flags; the session keeps its saved `--settings`). The pin is recorded in `run.json` as `claude_gateway` (absent means unpinned), and resume on an isolated checkout requires a recorded pin that is still listed, refusing otherwise. `vibe` and `codex` arms are never refused on their own and never read the config, a `claude` arm reads the config whenever one exists, and a matrix containing any refused arm launches no arm. A malformed or unreadable config, a config that is not a JSON object, or a `claudeGateways` entry that is empty after normalization fails a gated request with an error naming the config file. Managed settings outrank CLI settings and are admin-controlled, so herder trusts them; MDM and server-managed policy, gateway sign-in, and network proxies are outside this check. Claude Code runs background sessions under a per-config-dir service that keeps the environment and credentials it started with, so under a service started with another gateway or a host-managed credential a pinned launch cannot authenticate and sends nothing (the run shows `blocked`, "Not logged in"); under a service started without the listed gateway's credential, Claude may instead send a saved claude.ai login to the listed gateway (material still reaches only the listed gateway; this is unmeasured); start the service from a shell that has the listed gateway, or stop it with `claude daemon stop --keep-workers --any`.

## Dispatch with verification

```sh
herder dispatch --executor codex --repo . --brief /tmp/task.md --path src/ --check 'cargo test --locked'
```

Repeat `--check` in execution order to arm coordinator-supplied shell commands for the dispatched attempt. After the launch returns, the same foreground invocation waits for the worker to finish, checks the recorded dispatch scope and runs the evidence collector and supplied commands from `--repo` with stdin closed. The coordinator can run this invocation as a background job. Use `--name` to look up the already recorded worker while dispatch is still running. With one or more `--path` values, scope also requires a checkout change since dispatch. With no `--path`, the scope check allows no new changes and cannot detect missing work on a direct dispatch. Repeated `--model` cannot be combined with `--check`. A `--pane` remains a separate view of the worker. Pass `--ignore-glob <GLOB>` (repeatable) or `--no-default-ignores` to tune the untracked-artifact ignores for the post-run scope check; on dispatch they require `--check`.

`--check-timeout <SECONDS>` gives the supervisor and checks one deadline after the normal launch returns. It defaults to 3600 seconds. On timeout during a command, herder terminates the command's process group. Checks must run in the foreground and return an exit status. Keep the supervisor alive to enforce the deadline. The timeout leaves the worker under its executor's control. Launch failure, failed or blocked worker, timeout, scope violation, failed check or a superseded attempt all make checked dispatch exit 1. Exit 0 requires a finished worker and passing verification. For Codex, herder also requires the latest complete turn event in the dispatched attempt's stream tail to be `turn.completed`.

Checked dispatch retains the normal launch output and adds `data.verification` in JSON with the original `attempt`, `verdict`, and scope and command results. A skipped verification has a null verdict and a brief message. Human verification results go to stderr. The verdict uses the normal attempt-scoped verification record. Wait, status and ls only observe; resuming a worker starts an attempt without an armed check. Supply read-only, repeatable commands from the coordinator's own trusted instructions. A concurrent resume rejects a stale verification result. A check that has already started can still have side effects.

## Resume, retry and request IDs

Resume requires a non-empty delta brief. The delta can use `<task>`, `<verification_loop>` and `<constraints>` without dispatch's full brief contract. The previous report stays current while the resume is pending. Vibe and Codex require a new PID with the same executor identity.

`herder resume` also accepts per-attempt overrides, validated per executor and recorded on the attempt: `--time-limit <SECONDS>` (same semantics as dispatch; Claude accepts it, Vibe passes it as native `--time-limit`), `--effort <LEVEL>` (Codex only; Vibe thinking is new-sessions-only and Claude forks the session when launch flags are passed), and `--override-extra` with replacement executor arguments after `--` (Codex and Vibe; review-mode Codex extras are revalidated). Antigravity does not support resume. `--request-id` replay protection covers these overrides: a replayed key returns the recorded run without another launch.

For Codex, a new PID and a matching `thread.started` record in `events<N>.jsonl` confirm the resume. Before that event, a live candidate shows as `starting`. If the new worker dies before opening a thread, Herder records the attempt as `failed` so the next resume can use the next attempt number. The old PID or a reported completion without the event leaves the resume `unconfirmed`. A conflicting thread ID reports `identity_mismatch`.

After correcting a recorded pending-resume error, `herder resume` retries the same attempt using its previous identity when the executor confirms no live worker. Running or unknown executor states block retry. Executor rejection diagnostics still apply, including Vibe's refusal to reuse existing attempt evidence files. A conflicting Codex thread event blocks retry.

`herder resume --request-id KEY` makes a resume idempotent. KEY is 1 to 200 bytes with no control characters. Before launching, herder records the request ID and attempt in `run.json` under `request_attempts`, in the same saved mutation that marks the resume pending. Replaying a known KEY with byte-identical `--brief` content returns the recorded run and observation without another launch, whatever its state. The same KEY with different bytes is rejected.

A new KEY never takes over a pending attempt reserved by another KEY. A resume without an ID cannot rewrite an input file reserved by a KEY with different content. A stored request means herder accepted it, not that the agent received it or succeeded. A failed or unknown launch is never automatically relaunched under a replayed key.

Codex `status_classic.sh` inspects the newest resumed attempt itself. Herder passes no attempt suffix and checks the reported PID against the resumed worker. Codex resume scripts supplied through `HERDER_SKILLS_DIR` must write the numbered `events<N>.jsonl` stream with the worker's `thread.started` event.

## Claude identity, profiles and resume

Claude profile precedence is `--profile`, `CLAUDE_CONFIG_DIR`, then explicitly none, which uses Claude's default. Dispatch detects trust failures; for managed `--worktree` launches it also seeds worktree trust from a trusted source repo as described above, and a trust failure's remediation names the source repo rather than the deleted worktree.

For new Claude runs, the profile needs to trust the repository only. At the end of each reply, the Stop hook saves the latest nonempty reply as the report for that attempt. After it flushes the report to disk, Herder independently waits for Claude to confirm the same worker has finished and is idle with no work queued, running or scheduled. It then releases the worker process. `wait`, `status`, `report` and `verify` work after release. Resuming the session reuses the hook.

Herder starts Claude background sessions one at a time across processes that share a state directory.
Parallel Claude dispatches wait for each other's launch gate to finish.
Herder coordinates launches using `claude-launch.lock` in the state directory.
This works around a Claude Code 2.1.327 bug where simultaneous `claude --bg` launches can kill one of the sessions during startup.

Initial Claude dispatch failures before acceptance remain terminal. Once Claude prints an accepted short ID, a later launch gate failure returns exit 1 but retains that ID and its diagnosis in `run.json`. Use status to observe that worker; do not relaunch it. Status validates the working directory and a nonempty full session identity before recording it, then requires the same identity on every query and before stop. Gate errors remain historical facts even when the worker later runs or finishes. Existing failed records are unchanged and are not automatically attached to workers.

Claude resume stops a settled session if it is still live, then wakes the same session with its saved options and recorded profile. No launch flags are replayed. Herder rejects unexpected copies and attempts to stop copies whose IDs it can parse. It reports unparseable IDs and stop failures; a copy can require manual cleanup. Failed pending resumes can retry the same attempt.

### macOS memory pressure sweep

The optional [LaunchAgent template](../packaging/launchd/dev.shaance.herder-claude-pressure.plist) runs `herder claude-pressure-sweep` every five minutes. The command checks macOS memory pressure before looking up any runs and again before each release. During warning or critical pressure, it checks for live Claude workers owned by the configured Herder state directory. A worker is eligible when Claude confirms it is done, has no pending work, and has been idle for more than an hour. The current attempt must have a saved report for that worker. Herder skips jobs when the necessary Claude records are missing or disagree.

Keep the LaunchAgent on launchd's standard scheduling. Background throttling can delay Claude's roster lookup past its timeout while the system is under pressure.

Copy the template to `~/Library/LaunchAgents/dev.shaance.herder-claude-pressure.plist`. Set the absolute path to an installed Herder binary, the `PATH` entry to include the directory containing `claude`, and `StandardErrorPath` to a file in an existing user-writable directory. An npm-installed Claude also needs the directory containing `node` on `PATH`. Use a stable install path that stays valid after updates. If Herder uses a custom state directory, add the absolute `HERDER_STATE_DIR` to the plist's `EnvironmentVariables`. Run the following as the logged-in user.

```sh
plist="$HOME/Library/LaunchAgents/dev.shaance.herder-claude-pressure.plist"
service="gui/$(id -u)"
plutil -lint "$plist"
launchctl bootstrap "$service" "$plist"
launchctl print "$service/dev.shaance.herder-claude-pressure"
```

Use `launchctl print "$service/dev.shaance.herder-claude-pressure"` to check the last exit status and read `StandardErrorPath` if the sweep failed. Use `launchctl bootout "$service/dev.shaance.herder-claude-pressure"` to unload the job. The report-triggered release works independently of launchd.

## Stop

Stop requires a running or blocked worker with a matching recorded identity. Claude uses `claude stop`; Vibe, Codex, and Antigravity receive TERM only after the PID's command matches the run. Stop waits briefly for exit. If exit is not confirmed, it reports `stop sent` with exit 0; use status to confirm.

If Herder refuses to stop a live Codex candidate because its thread ID conflicts, inspect the process, stop it manually, and dispatch a fresh run.

## Verify, scope and baseline

For a protected direct Codex work order, include `--request-id KEY --expected-head FULL_SHA --accept-with /absolute/check` and one or more `--path` values on `dispatch`. Herder requires a clean Git worktree and binds the original attempt to that baseline and executable. Codex has workspace write access. Herder uses the prefixes to audit Git-visible changes after execution and leaves edits in the worktree if verification fails. After the worker finishes, run `herder verify ID --repo ROOT --path ALLOWED_PREFIX --accept-with /absolute/check --json`. Supply the path prefixes that the host currently authorizes. Herder verifies eligibility and audits the authorized paths before it runs the checker. If the audit finds no checkout change since dispatch, Herder records a failure, skips the host check and releases the writer slot. It records the first completed verdict, including the attempt, scope audit and host check. Later calls return that receipt even if the files change. Run `herder status ID` to see the worker state and protected acceptance verdict, or add `--json` for the saved check details.

A report is never proof. Verification is separate from lifecycle and approval. Dispatch records the Git baseline commit. Verification checks committed, staged, unstaged and untracked paths against that baseline, then runs the evidence script and requested commands. Records without a baseline load, but scope verification fails explicitly. When effective path prefixes exist, scope also requires a checkout change since dispatch. A verdict belongs to its attempt; a resumed attempt starts unverified. Because the baseline belongs to the run, a resumed attempt can pass with changes from an earlier attempt.

`herder verify` and checked `dispatch` accept repeatable `--ignore-glob <GLOB>` to exclude matching untracked files from the baseline scope check, and `--no-default-ignores` to disable the built-in ignores for untracked `__pycache__`, `.pytest_cache` and `.DS_Store` artifacts. Tracked changes and deletions are never ignored, and both flags conflict with protected `--accept-with` verification. Herder also injects `PYTHONDONTWRITEBYTECODE=1` into verify checks and worker launches so Python bytecode caches do not fail scope.

`herder verify <run> --timeout <SECONDS>` (conflicting with `--accept-with`) bounds the scope checks and check commands. Each check command runs in its own process group with captured stdio, so a grandchild holding the command's output cannot hang the read; a check command that reaches the deadline receives SIGTERM, a two-second grace and then SIGKILL, and background grandchildren are reaped when any check command exits, pass or fail. Scope git calls stay bounded by the same deadline but are read-only and killed outright when it expires. External SIGTERM or SIGINT received while a check command runs terminates its whole process group before Herder exits, and a command that finishes after the deadline is recorded as timed out, never as passed. A timed-out command records no exit code, commands that would start after the budget is spent are recorded as skipped with no exit code so later implicit reuse keeps the full command list, and the failed verdict is still saved under a fresh lock with exit code 1. JSON `verify` replies add top-level `data.verification` (the saved verdict with its checks, timestamp and attempt) and `data.changed_files` (the sorted, verbatim checkout changes the scope audit found, empty when the audit could not run).

If you allow only `src/`, verification fails when a draft in `notes.txt` is restored to `HEAD`, deleted or committed, even if Git now shows a clean checkout. An untouched draft can stay in place. Herder reports changes since dispatch. It cannot tell who made them or recover lost content.

For a read-only review, dispatch with `--mode review` and omit `--path`. Once the worker finishes, run `herder verify <run>`. The scope check fails if Herder detects any change since dispatch. An untouched draft can stay in place. Deleting it fails the check. A confirmed resume keeps the run's mode and baseline.

New dispatches and handoffs record `run.mode` as `review` or `direct`. If a direct run or an older record without a mode has no saved paths, `verify` still requires `--path`. Supplying paths replaces the recorded prefixes for that check only. Any nonempty set of paths requires a change within scope, even for a review.

Verification rejects starting, running and blocked workers. A pending launch or resume also blocks verification until Herder saves the worker identity. A confirmed run can still be verified when a status query returns `unknown`, so inspect the evidence first.

Explicit `--check` commands take precedence. If omitted, verify reuses commands from the latest verification of this run that recorded any. If this run has no commands and has a goal, verify looks for the most recent verification with commands from another run in the same repository and goal. If no commands are found, verify runs only its built-in checks. Human output names the source run when commands are reused.

This reuse applies across reviews and direct tasks. For example, `--check true` on a review saves `true`. The next task in the same goal and checkout could inherit `true` and skip the tests you expected. Pass required tests explicitly, for example `herder verify <run> --check 'cargo test --locked'`. Ordinary verification audits the checkout before running commands. Keep them read-only and safe to repeat.

After rebasing a worker branch, use `herder verify <run> --baseline <new-upstream-rev>` to verify against and persist the new commit baseline. Verification counts committed work from the replacement commit. A file that was dirty outside the authorized paths keeps its exemption only if the rebase restores both its contents and its staged state; use `git stash pop --index` to keep a staged edit staged. Invalid revisions fail without changing the run record. A protected run's baseline cannot be replaced. Review the evidence before publishing as coordinator.

For a file already dirty at dispatch, Herder can miss a change to the executable bit alone if you leave it unstaged. It can also miss marking an existing untracked draft with `git add -N` (intent to add). If either is the only change, a review without paths can pass. A check that requires a change fails because Herder detects none.

After a rebase that merges upstream edits into a file dirty at dispatch, `--baseline` still counts those edits as a checkout change since dispatch. For records saved before dirty snapshots existed, verification counts files dirty at dispatch as changes.

Older runs could record a file through a parent symlink. If the saved link matches the parent, verification knows the file was already outside the checkout. If Git ignored the link or Herder cannot tell which directory entry an older name refers to, verification counts the path as changed. Check the path before accepting the work.

## Paired reviews

For paired read-only reviews, write one brief containing `<task>`, `<action_safety>`, `<default_follow_through_policy>` and `<structured_output_contract>`. Dispatch it to each executor with the same goal; select a Codex model, and repeat `--model` to review with several Vibe models. Use the review models your host instructions name.

```sh
herder dispatch --mode review --executor codex --model <codex-model> --brief /tmp/review.md --repo . --goal paired-review --name codex-review
herder dispatch --mode review --executor vibe --model <vibe-model-1> --model <vibe-model-2> --brief /tmp/review.md --repo . --goal paired-review --name vibe-review
herder wait <id1> <id2> <id3> --all
```

Repeated `--model` launches one recorded run per model and prints every run ID. A supplied `--effort` applies to every run. With `--name`, each run is named `<name>-<model>`; otherwise it uses its generated ID. Repeating `--model` is allowed only with `--mode review`, is refused for handoffs, and requires distinct model values. This limits each direct-mode dispatch to one worker in the worktree. If a later launch fails, runs already started stay listed beside the error. Wait on all printed run IDs, then read every report.

Herder sandboxes Codex review dispatches and handoffs read-only. For reviews recorded by this version, herder saves the read-only sandbox flag in the executor arguments and replays it on each resume. Older review records without a saved sandbox flag resume with the launcher's default. Start a fresh review when you need read-only enforcement for an older run. Herder accepts a single explicit read-only sandbox and rejects sandbox config overrides and bypass flags before recording the run. Claude and Vibe review runs rely on the brief's read-only instruction alone. Vibe runs with `--auto-approve`.

## Handoff

When a coordinating conversation moves to another agent, write the continuation context yourself, including decisions, constraints, remaining work and explicit authorizations, in a plain UTF-8 document. Stop editing the task and repository, then run:

```sh
herder handoff --executor claude --brief /tmp/HANDOFF.md --repo . --path src/
```

Handoff reuses dispatch's options, launch, store and `--pane`, but accepts a plain continuation document instead of a structured implementer brief. It snapshots the document's full bytes into the run's `input.md` behind a standard continuation contract and sends that durable input to the worker. The generated prompt still passes the same brief linter as dispatch. Missing, empty, whitespace-only or non-UTF-8 documents fail before launch and leave no run record. Later edits or deletion of the original cannot change what the worker receives, and the document is never printed to stdout.

Handoff launches a continuation only: it does not transfer hidden conversation, stop another writer or prove the context was understood. The launch result is launch evidence only. Use `--pane` for Claude attach in Rex. `--mode review` instructs the receiver to stay read-only and applies the same Codex sandbox as review dispatch. The generated prompt tells the receiver not to delegate or publish unless the continuation document or the user expressly authorized it; herder does not enforce this as an OS restriction.

## Rex panes and environment

[Rex](https://superlogical.com) is a macOS terminal in invite-only public beta. `--pane` opens a Claude attach pane or starts `herder wait` in a new pane for a Vibe, Codex, or Antigravity worker. A finished Claude worker may be released while its pane is open. Run `claude attach <native-id>` again to reopen that session, or use `herder resume` to send the next work order. The initial wait pane closes when the wait exits. A restored wait can return to a shell and leave its output visible. Vibe and Codex launch and resume scripts receive no inherited `REX_SESSION`, `REX_BLOCK` or `REX_SERVER`.

To opt in to restoring eligible waits after a Rex server restart, add a trust rule to your [Rex configuration](https://www.superlogical.com/rex/docs/customize/resume-rules).

```lua
rex.set("resume.trust.herder_wait", {
  command = { "/absolute/path/to/herder", "wait", "--run-dir",
              rex.match.under("~/.local/state/herder/runs") },
})
```

Replace the executable with the exact path Herder reports. Run `rex block call -b MONITOR_BLOCK program_resume_records` to see the reported command for a running monitor, or use `realpath "$(command -v herder)"` for a direct installation. If this points into a versioned Homebrew Cellar, refresh the rule after upgrading Herder. With a custom `HERDER_STATE_DIR`, use the canonical absolute path to its `runs` subdirectory. Check the active rules with `rex config check`.

The rule authorizes only the observer command. Rex uses its usual shell when no rule matches.

## MCP companion

`herder-mcp` exposes checkout inspection, read-only reviews, goal status, bounded waits and reports over stdio; see [the MCP guide](../mcp/README.md) for setup. It supports bounded multi-repo and multi-executor delegation: repeatable `--allow-root <DIR>` lets callers pass a per-call `repo` under those prefixes instead of one fixed `--repo` (one of the two is required), `--executor` sets the default executor and repeatable `--allow-executor` the selectable ones, and `--model`, repeatable `--allow-model` and `--allow-any-model` bound model choice. Guarded `--write-path`/`--write-check` implementation stays Codex-only and applies only to `--repo`; Vibe and other non-Codex reviews rely on the brief's read-only instruction, not a read-only sandbox.

## Legacy records

Legacy `starting` intents load as running. Untagged legacy verdicts belong to attempt 1.

## Agent permissions

herder is a plain CLI, so any agent that can run shell commands can coordinate with it. Each host needs herder to run with normal user access because dispatch starts other agent CLIs that use the network and their own config directories.

Claude Code can allow `Bash(herder:*)` in settings or ask for command approval. Codex can add `prefix_rule(pattern=["herder"], decision="allow")` to `~/.codex/rules/default.rules`; Codex then runs herder outside its sandbox without prompting. Without the rule, read commands work in the `workspace-write` sandbox and writes fail with "Operation not permitted". Vibe can ask for approval or run the session with the `auto-approve` agent. The [skill](../skill/SKILL.md) is the same for every host; install it as a skill in each one.
