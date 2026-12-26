# Architecture

herder is a Rust CLI for a coordinator running Claude, Vibe, Codex, or Antigravity (`agy`) workers.
It launches and tracks workers, reads their reports, and records verification.
The coordinator chooses the executor and model, reviews results, and handles
approval and publication. See [`src/main.rs`](../src/main.rs) and
[`src/handlers.rs`](../src/handlers.rs) for the command interface and routing;
[`src/dispatch.rs`](../src/dispatch.rs) and [`src/wait.rs`](../src/wait.rs) hold
the dispatch and wait commands, and [`src/output.rs`](../src/output.rs) defines
what commands return to [`src/render.rs`](../src/render.rs).

## Run record

Each run has a herder-generated ID and a directory under
`~/.local/state/herder/runs/<id>/`. `HERDER_STATE_DIR` replaces the default root.
[`src/store.rs`](../src/store.rs) owns directory creation and record IO.

`run.json` records the dispatch mode, repository, baseline commit, paths dirty at
dispatch with their staged state, brief location, executor and native identity,
launch state, attempt, resume request IDs, and verification results. The
optional name and goal help coordinators find and group runs.
[`src/domain.rs`](../src/domain.rs) defines the record and its state types.

`input.md` is the stored dispatch brief or generated handoff input. Resume
inputs use `input2.md`, `input3.md`, and so on. Reports use `final.md` for the
first accepted attempt and `final2.md`, `final3.md`, and so on for later ones.
Executor scripts write logs, identities and other evidence in the same directory.
A pending resume keeps the previous accepted attempt and report current.

Dispatch prepares a hidden `.ID.pending` directory, writes `run.json`, then
renames the directory into place before launch. Record updates use a temporary
file and rename while holding the run's advisory `run.lock`. Mutating commands
wait up to two seconds for the lock; readers try once and return recorded state
with busy evidence if it is held. `ls` skips hidden staging directories and
reports a broken published run without hiding other runs.

## Lifecycle and observation

Dispatch reads the input once, lints those bytes through a private snapshot
outside the checkout and state directory, stages the same bytes for every
model, records the launch intent, then starts the worker. A brief that is not a
regular, nonempty file is handed to the linter unread.
The native session or thread identity and, where applicable, PID are recorded
when confirmed. A launch gate can leave a run starting while later status calls
recover identity from evidence. Claude acceptance is saved before its gate.
[`src/runs.rs`](../src/runs.rs) owns launch, observation, stop and resume.

| State | Meaning |
| --- | --- |
| `starting` | Launch is recorded but not yet confirmed. |
| `running` | The executor reports active work. |
| `blocked` | The executor reports a wait, such as a Claude permission prompt. |
| `finished` | The executor reports completion. |
| `failed` | Launch or executor work failed. |
| `stopped` | Work stopped or herder confirmed a stop. |
| `unknown` | Evidence is insufficient or conflicts; inspect it before acting. |

Status reconciles the record with a fresh executor query. Unknown observations
include a cause ([`src/domain.rs`](../src/domain.rs)):

- `query_failed`: a query failed, timed out or could not be interpreted.
- `identity_mismatch`: recorded and observed process or session identity differs.
- `record_disagrees`: executor state conflicts with the recorded state.
- `unrecognized_status`: the executor returned a state herder does not recognize.
- `unconfirmed`: launch or resume evidence has not confirmed the expected state.

Executor queries have a ten-second timeout. `herder wait` polls until any run settles, or
all runs with `--all`; unknown at timeout is an error. Stop checks identity
before signaling and may report that the stop was sent without confirming exit.
Resume records a pending attempt before launch. Identity confirmation advances
the attempt, as does a confirmed Codex worker failure before it opens a thread.
An optional request ID makes replay of the same input return the recorded request.
For a scripted resume, `resume_worker_dir` records the path spelling passed to
the worker alongside the attempt reservation. Exact-directory waits use it to
match the worker's command line when that spelling resolves to the selected run.

For a pending Codex resume, Herder reads the numbered `events<N>.jsonl` stream
from the beginning and checks the first newline-terminated `thread.started`
record against the previous thread ID. Acceptance also requires a new PID and
agreement with executor files and the status PID. Without the event, a new live
worker reports `starting`, and a new failed worker advances the attempt as
`failed`. A conflicting event blocks retry.

For a pending Vibe resume, a newline-terminated first line of `events<N>.jsonl`
whose `sessionId` differs from the previous session is an identity mismatch: it
blocks acceptance and retry. Without such a line, a new PID with the recorded
session is accepted.

## Executor adapters

[`src/process.rs`](../src/process.rs) embeds the shell scripts in
`vendor/ai-skills` into the binary. The shared scripts lint briefs and collect
evidence. [`src/scripts.rs`](../src/scripts.rs) runs Vibe and Codex launch,
status and resume scripts, parses their evidence, and checks native identity.
Vibe and Codex launch and resume clear inherited Rex session variables. Models
and extra executor arguments are recorded and passed again on resume.

`src/scripts.rs` also runs the Antigravity launch and status scripts. The launch
script starts a background process and reads its conversation ID from the first
JSON event. The status script reads the event stream and checks the process.
Herder has no Antigravity resume adapter.

Claude uses its CLI directly through [`src/claude.rs`](../src/claude.rs):
`claude --bg` starts or resumes a session, `claude agents` supplies status,
and `claude stop` stops it. The chosen profile is recorded and reused. Claude
resume uses the saved session options and rejects an unexpected copied session.

The launch settings register a Stop hook that calls herder with the run directory. Herder reads the latest reply from the hook payload and atomically replaces the attempt report when the reply is nonempty. During a pending resume, the hook writes the new attempt’s file so the launch gate can detect it while readers still see the previous accepted report.

Set `HERDER_SKILLS_DIR` to an ai-skills-shaped directory to replace the embedded
scripts with executable `<owner>/scripts/<name>.sh` files. The override applies
to both shared and executor scripts. Codex resume overrides must write the
numbered `events<N>.jsonl` stream used to confirm the thread. `herder doctor`
checks the required files and tools. In a Rex session, `--pane` adds a Claude
attach pane or a wait pane for Vibe, Codex, or Antigravity. Rex is optional.

## Managed worktrees and checkout isolation

`dispatch --worktree [REF]` resolves the spec (`from-head` or a Git revision) to one
commit SHA and creates a detached worktree per run at
`<state_dir>/worktrees/<id>` via `git worktree add --detach`, so matrix arms share one
pinned commit without touching the coordinator's checkout
([`src/worktree.rs`](../src/worktree.rs)). A drop guard removes the worktree if staging
or launch fails before it is defused. `herder clean <run>` removes a settled run's
managed worktree with `git worktree remove --force`, refusing active or unconfirmed
runs and preserving `run.json`, events and `final*.md` reports.

Before staging anything, dispatch, handoff and resume run the local-repo isolation
guard ([`src/isolation.rs`](../src/isolation.rs)). When the agent-report config
(`REPORT_CONFIG`, `$XDG_CONFIG_HOME/agent-report/config.json` or
`~/.config/agent-report/config.json`) lists the checkout under `localPaths` or one of
its normalized Git remotes matches a `localRemotes` fragment, `agy` arms are denied
with the `isolated_repo` outcome before anything is staged or launched, and a `claude`
arm is denied unless it carries no native extra arguments and its designated gateway
(the process env `ANTHROPIC_BASE_URL` when set, otherwise the profile settings'
`env.ANTHROPIC_BASE_URL` string) is listed in the config's optional `claudeGateways`.
Admission returns the gateway as a value instead of a bool: dispatch records it on the
run (`claude_gateway` in `run.json`, absent meaning unpinned) and the launch reads that
record rather than re-deriving the route, pinning it through herder's own `--settings`
`env` and a scrubbed child environment ([`src/claude.rs`](../src/claude.rs)) so settings
sources the guard cannot see cannot reroute the worker. Resume admission requires the
recorded pin to still be listed in the current config. `vibe` and `codex` arms never
read the config on their own, a `claude` arm reads it whenever one exists, and without
a config the guard is inert. The operator-facing trust boundary — managed settings,
the per-config-dir background service and its `claude daemon stop` remedy — is stated
in [the reference](reference.md#dispatch-and-executor-arguments).

## Verification

[`src/verify.rs`](../src/verify.rs) checks the Git baseline recorded at
dispatch against `HEAD`, staged and unstaged changes, and untracked files.
Renames count as both source and destination. The audit includes every path
that was dirty at dispatch, even if Git no longer lists it. A committed change
or a change to the staged state relative to `HEAD` counts even when the working
copy still matches the saved content. For other paths dirty at dispatch,
verification compares the current content with the saved hash, including
whether the file exists. It compares symlinks by their target text and
stops at a symlink in a parent folder. The same rule applies to saved
snapshots. A recorded parent link means that files reached through it
were already outside the checkout. When Git spells that parent differently,
Herder checks the filesystem entry. Hard links share an inode, so Herder
also checks the name in its directory. Ambiguous names keep the path in
the audit. Replacing a file with a directory
or socket counts as a change. Older records without a staged snapshot skip the
staged-state comparison. An older herder that rewrites a record drops that snapshot.

The same set of changes determines both scope and whether the checkout changed.
Every change must fall under an authorized `--path`. Verification uses dispatch
paths unless supplied to `verify`. When those effective paths are nonempty,
scope also requires at least one change. Standalone verification accepts an
empty set of paths only when the run records review mode. In that case any
detected change fails scope. Older runs have no mode.
A missing baseline fails scope checking.
`--baseline` validates and records a replacement commit for work after a rebase.

Verification also runs the shared evidence collector and each `--check` through
`sh -c` in the repository. The Rust scope check owns path enforcement; the
collector records a worktree summary. All checks must exit zero for a pass.
The verdict is attached to the attempt that was current when checks began;
checks run without the run lock, then the record is reloaded and updated.
Protected verification (`--accept-with`, [`src/guard.rs`](../src/guard.rs)) is
the exception: it keeps the run lock through the host check until the receipt
is saved, repeats the scope audit only after a successful host check, and saves
its first verdict as an immutable receipt.
Verification refuses starting, running and blocked workers. A pending launch
or resume also blocks verification until Herder saves the worker identity.
If that write fails, the launch state and attempt stay as recorded. A confirmed
run can still be verified when a status query returns `unknown`. The worktree
remains live during checks. The coordinator decides whether to accept the result.

With `dispatch --check`, the dispatch process keeps the check commands and original
checkout, baseline and attempt in memory. It owns the post-launch deadline
and starts verification only after that attempt finishes. Codex also requires
`turn.completed` from the dispatched attempt's own event stream. The check processes
run outside the run lock. Herder checks that the attempt is still current between
commands and under the lock before saving a verdict. The remaining deadline
bounds lock acquisition for the verdict. Plain observation never runs
verification commands.

## Handoff

`herder handoff` accepts a nonempty UTF-8 continuation document. It adds a standard
contract, stores the document's bytes in `input.md`, lints the result and uses
the dispatch launch path. Review mode instructs the receiver to stay read-only.
For Codex, dispatch also records the read-only sandbox flag in `extra`, which the
launcher replays on resume. Invalid input fails
before launch. The coordinator supplies the context and stops its own edits;
launch alone cannot transfer hidden conversation or prove understanding. See
[`src/handoff.rs`](../src/handoff.rs) and [`src/dispatch.rs`](../src/dispatch.rs).

## Design rules

The local MCP companion exposes the same checkout and run records to several clients. The host owns routing and write permission. The CLI owns request replay and verification. [MCP delegation decision](decisions/0002-mcp-delegation.md)

- When parsing input, resolving identity, or committing a result establishes a fact, pass that fact to its consumer in the type instead of re-deriving it, re-reading it, or calling `expect`. Add a type only when it deletes an existing re-check, re-read or `expect`. The rule covers facts herder itself established; checks of external state that can change, such as executor files and the process table, stay where the state is used.
