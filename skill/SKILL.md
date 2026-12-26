---
name: herder
description: Use when coordinating other agents or asked to dispatch, track, read reports from, or verify agent runs across executors.
---

## When to use

Do ordinary reviews yourself. Use Herder when the task calls for a separate
worker or an existing run.

- For a known run ID, call the registered Herder MCP `report` directly. If the
  run is still in progress, use `wait` if available or check `status`, then
  read the report when ready.
- Before commissioning a paid Codex review, compare the intended Git worktree
  root (`git rev-parse --show-toplevel`) with `configured_dir` and `repo`
  from MCP `checkout`. If `checkout` is unavailable, check the registered
  `--repo`. When the worktree matches and the goal authorizes the review and
  quota use, call `delegate` and save its run ID.
- Use the CLI when MCP is disconnected, the operation or executor is unsupported,
  or the user asks for the CLI. Respect explicit holds and registration
  restrictions through either interface.
- A run can exist while its report is pending. If a run is missing, compare
  `state_dir` from MCP `checkout` and `herder context --repo .` before
  concluding it is absent. With older builds, check each host's configured
  `HERDER_STATE_DIR` or the default `~/.local/state/herder`.

## Following a goal across handoffs

Use the checkout-bound `work_status` MCP tool or `herder work show GOAL --repo PATH --json` to find the next owner, linked attempt, and observed progress. When coordinating a new slice, declare the assignment before dispatch, then link its run ID and attempt once available. Check executor confirmation before describing the worker as started. If a link is missing, look for the existing dispatch receipt before creating another worker. A worker or coordinator may report a step or blocker when it changes. Silence and a self-reported blocker alone do not authorize stopping a run. [CLI examples](../docs/reference.md#goal-work-visibility)

## CLI workflow

1. Run `herder doctor` for the intended executor and profile.
2. Prefer briefs outside `--repo`; files already dirty at dispatch are excluded from verify scope only while their contents and, for runs that recorded it, their staged state remain unchanged. Direct-mode briefs require
   `<task>`, `<workstream_contract>`, `<implementation_authority>`, `<action_safety>`,
   `<default_follow_through_policy>`, `<verification_loop>`, `<economy_contract>` and
   `<structured_output_contract>`. Review-mode briefs require `<task>`, `<action_safety>`,
   `<default_follow_through_policy>` and `<structured_output_contract>`. Include scope and checks.
   Name every skill the worker must load (for example `$write-rust`); workers do not reliably load them unasked.
3. Use `herder dispatch`; retain the printed run ID, name and optional goal label.
   Status, report, stop, resume, verify and wait also accept a unique dispatch
   `--name`; existing IDs take precedence; ambiguous or unknown names list matches or similar names.
   Dispatch defaults to `--mode direct`; use `--mode review` for read-only briefs.
   Dispatch and handoff accept `--effort <LEVEL>`. Codex and Claude use `low`, `medium`, `high`,
   `xhigh`, `max` or `ultra`; Vibe uses `off` through `max`, mapped to `--thinking` at launch
   (new sessions only), subject to executor and model support. The executor's configured
   default applies when both herder's `--effort` and native effort arguments are omitted. With
   the herder flag omitted, native effort arguments after `--` are forwarded and `requested_effort`
   remains empty; Vibe then uses the model alias's `thinking` setting.
   Use medium effort for bounded direct-mode Codex work orders.

   ```sh
   herder dispatch --executor codex --effort medium --brief /tmp/work-order.md --repo .
   ```

   When you know how to verify the outcome, use checked dispatch for a single worker.
   Pass the scope with
   `--path`, repeat `--check '<command>'` for coordinator-owned commands, and
   choose a post-launch budget with `--check-timeout <secs>`. Omit `--path` when
   the worker is expected to leave the checkout untouched. Keep checks read-only
   and safe to repeat. Run the dispatch in the host's background mode when it can
   wake you on exit, such as a Claude Code background Bash call, never with a shell
   `&` or `nohup`: a non-interactive shell starts `&` children with SIGINT ignored,
   and the worker and every check can inherit that. Use a unique `--name` to inspect the
   worker while it runs.

   ```sh
   herder dispatch --executor codex --effort medium --brief /tmp/work-order.md --repo . \
     --name checked-work --path src/ --check 'cargo test --locked' --check-timeout 1800 --json
   ```

   Exit 0 and `data.verification.verdict == "pass"` confirm verification for the
   dispatched attempt. With `--path`, a pass requires a checkout change since
   dispatch. For a read-only review, use `--mode review` without `--path`.
   If `herder status <run> --json` shows `data.run.mode` as `review` and no
   authorized paths, `herder verify <run>` checks for edits. It can reuse saved
   commands from the same checkout and goal.
   Pass required tests explicitly. Avoid `--check true` in a shared goal
   because later tasks can inherit `true`.

   Vibe/Codex resume replays the recorded model and extra arguments after `--`;
   Codex also replays the requested effort. `herder resume` also accepts per-attempt
   `--time-limit`, `--effort` (Codex) and `--override-extra`.
   For Claude runs, trust the repository and put the report in the worker's last reply. Herder saves it and releases the worker once Claude confirms the session is finished and idle, even without a waiter. `status`, `report`, `wait` and `verify` still work after release.
   Use `herder resume` to wake the same Claude session with its saved options and profile. Herder releases any settled process still resident before waking it, and stops and rejects unexpected copies.
   On macOS, operators can install the optional [pressure sweep](../docs/reference.md#macos-memory-pressure-sweep) for idle Claude workers.
4. Follow progress with `herder ls` and `herder status`. Check the verdict for the displayed attempt separately from worker state. Wait for a pending resume to resolve before verifying.
   Use `herder status <run> --tail <N>` (1–1000) for the current launch attempt's last N stream lines capped at 500 characters each (`data.tail` in JSON).
   Vibe/Codex status evidence carries `stream_age_s` (seconds since the stream last
   changed) and, for a live Codex run, `running_command:`.
   Use `herder wait <run>...` for any settled run, or `--all` for all runs;
   `--timeout <secs>` defaults to 3600. It polls every 5 seconds. When the wait
   condition is met, it exits 0 if every settled run is finished, or 1 if any
   failed, stopped or blocked. A timeout also exits 1. Unknown observations can
   clear during polling. Without `--all`, another settled run can satisfy the wait. Final output
   lists every run and report path, with last-evidence diagnostics at timeout.
   Example: `herder wait run-id --timeout 60`. For wall-clock budgets, dispatch
   `--time-limit <secs>` (native on Vibe) with `wait --soft-deadline <secs>` and optional
   `--wrap-up` to stop timed-out workers and harvest partial findings.
   When Rex is available, `--pane` opens a pane. A Claude pane can lose its live worker when Herder releases it. Run `claude attach <native-id>` again to reopen that session, or use `herder resume` to send the next work order. Vibe/Codex panes use `herder wait` and close on exit. Read `herder report`.
5. Inspect the actual changes and the attempt's recorded verdict. For implementation,
   if checked dispatch was unavailable or the run resumed, run `herder verify` with
   scope paths and coordinator-chosen checks for the current attempt. Untracked
   `__pycache__`/`.pytest_cache`/`.DS_Store` are ignored by default; tune with
   `--ignore-glob`/`--no-default-ignores`.
   After rebasing, use `herder verify <run> --baseline <new-upstream-rev>` to replace
   the recorded scope baseline. Invalid commit revisions leave the run unchanged.
   A protected `--accept-with` run keeps its original baseline.
   Resolve each review finding or record its approved deferral.
6. The coordinator handles approval and publication outside herder.

For paired read-only reviews, write one brief containing `task`, `action_safety`,
`default_follow_through_policy` and `structured_output_contract`. Dispatch it to each
executor with the same goal; select a Codex model, and repeat `--model` to review with several
Vibe models (use the review models your host instructions name):

```sh
herder dispatch --mode review --executor codex --model <codex-model> --brief /tmp/review.md --repo . --goal paired-review --name codex-review
herder dispatch --mode review --executor vibe --model <vibe-model-1> --model <vibe-model-2> --brief /tmp/review.md --repo . --goal paired-review --name vibe-review
herder wait <id1> <id2> <id3> --all
```

A repeated `--model` launches one recorded run per model, named `<name>-<model>`, and
prints every run ID. It is refused outside `--mode review` and for handoffs, because
one worktree has one writer, and when a model repeats, because both runs would share
one name. For cross-executor matrices or isolated direct writers, repeat
`--arm <executor>:<model>[@<effort>]` with `--worktree [from-head]` (fresh managed
worktree per worker, removed with `herder clean <run>`). If a later launch fails, the
runs already started stay listed beside the error. Wait on all printed run IDs, then
read every report.
Herder launches Codex review runs read-only and replays the saved sandbox flag when
resuming reviews recorded by this version. Older review records without a saved sandbox
flag resume with the launcher's default. Start a fresh review when you need read-only
enforcement for an older run. Claude and Vibe review runs rely on the brief's read-only
instruction alone. Vibe runs with `--auto-approve`.

## Antigravity CLI (`agy`)

Use the Herder CLI for Antigravity. MCP `delegate` launches read-only reviews on any
allowed executor (Codex by default); guarded `--write-path`/`--write-check`
implementation stays Codex-only.
[Antigravity setup and flags](../docs/reference.md#executor-agy) cover
sign-in and the first review. `herder doctor --executor agy` checks the tools;
it does not check credentials. Pass the model slug in `--model`.

```sh
herder dispatch --executor agy --mode review --model gemini-4-neon-high --brief /tmp/review.md --repo . --check true
```

Keep the brief outside the checkout and tell the worker to stay read-only.
Herder uses plan mode and skips interactive permission prompts. Checked dispatch
without `--path` audits Git-visible changes after the worker finishes. For a
follow-up, start a fresh dispatch with the context from the previous run.

For Vibe, Codex, and Agy, `herder stop` sends TERM to the worker and its visible
descendants, then KILL to surviving recorded descendants after a short grace period.
Repeat `herder stop` to signal survivors again. A process that detached at spawn and
was already reparented to PID 1 before the snapshot can survive.

## Handing off to another agent

When the coordinating conversation moves to another agent, write the continuation
context (decisions, constraints, remaining work, explicit authorizations) into a
plain UTF-8 file, stop editing the task and repository, then run
`herder handoff --executor claude --brief /tmp/HANDOFF.md --repo . [dispatch options]`.
Handoff reuses dispatch's launch, store and optional `--pane`, but accepts a plain
continuation document: its full bytes are snapshotted into `input.md` behind the
standard continuation contract and linted like any brief, so later edits cannot
change what the worker receives. It launches a continuation only: it does not
transfer hidden conversation, stop another writer, or prove the context was
understood; the launch result is launch evidence only. Invalid documents fail before launch
with no run record. `--mode review` instructs the receiver to stay read-only and
applies the same Codex sandbox as review dispatch. Delegate or publish only when
the document or the user expressly authorizes it.

## Rules

- Choosing the executor and model is the coordinator's job; herder never selects one. Vibe runs are auto-approve only.
- Dispatch, handoff and resume refuse `agy` arms and `claude` arms whose designated gateway is not listed in the agent-report config's `claudeGateways` on isolation-config checkouts (`isolated_repo` outcome); an admitted `claude` arm is pinned to the listed gateway at launch. An isolated `claude` arm takes no native extra arguments after `--`, and resume there needs the run's saved pin still listed; see [dispatch and executor arguments](../docs/reference.md#dispatch-and-executor-arguments).
- A worker report is never proof. Verify the actual output independently.
- Publish only after approval; herder does not publish or grant approval.
- Treat `unknown` as unresolved evidence, not completion or permission to retry.
  Its JSON `cause` and `herder status` cause line distinguish `query_failed`, `identity_mismatch`,
  `record_disagrees`, `unrecognized_status`, and `unconfirmed`; other states omit the cause.
- Preserve recorded identities and profiles. Consult command help for stop,
  resume, dispatch's `--pane` flag and executor limitations.
- When something surprises you, file it with `gh issue create -R Shaance/herder` only if the issue text contains no private setup details
  (local paths, hostnames, account or model routing). Otherwise, record the surprise in a local note outside any repository
  and mention the note in your own report or handoff. Continue with work that remains safe and understood. Do not paper over an executor disagreement.

All flag details and examples live in `herder <command> --help`.

## Codex runs from a background coordinator

Run checked dispatch itself in the background when verification is known at launch.
For an ordinary dispatch, run this command in the host's background mode, for example
a Claude Code background Bash call, not with a shell `&`. Give the host command a time
limit above `herder wait --timeout`: a Claude Code background Bash call is stopped after
30 minutes unless its own `timeout` is raised.

```sh
(
  rc=0
  herder wait "$run" --timeout 3600 || rc=$?
  herder report "$run" || :
  exit "$rc"
)
```

The host wakes the coordinator when the command exits, and the output ends with the final report if available.
The block always attempts `herder report` and exits with `herder wait`'s status, even with `set -e`.
Never write `sleep` or `kill -0` waiter loops. After context compaction, run `herder ls` and start a waiter only for runs that are `starting` or `running` and have no live waiter. An older waiter ends at its own timeout.

`herder wait` lists each report path. `herder report <run>` prints the path and then the contents of the current attempt's `final.md` (`final2.md` after one resume, and so on)
from `$HERDER_STATE_DIR/runs/<id>/`. The state directory defaults to `~/.local/state/herder`. For Codex, the launcher writes the run's last agent message there with `codex exec -o`.

Put Codex options after `--`. Herder replays them on resume.

- Attach an image with `-- --image=/abs/path/shot.png`. The `=` form passes one image path as a single argument.
  Keep attachments outside `--repo`, like briefs: new files inside it outside the authorized paths fail verify scope.
- Select a named Codex config profile with `-- -p <name>`. Codex layers settings from `$CODEX_HOME/<name>.config.toml`, such as the model and `model_reasoning_effort`, over its base configuration. Keep model IDs in that host file and out of briefs and skills. Codex silently ignores a missing profile and runs on its defaults, so check the file exists. Herder's `--effort` is passed as `-c model_reasoning_effort=<level>`, which overrides the profile's value.
- The Codex `workspace-write` sandbox blocks network access, so checks that bind local ports, such as test servers or emulators, can fail.
  Prefer running those checks yourself with `herder verify <run> --check '<cmd>'`, which runs outside the worker sandbox.
  If the worker must run them, `-- -c sandbox_workspace_write.network_access=true` opens all network access for that run, including connections beyond loopback. Use it only in direct mode and say so in the brief.
