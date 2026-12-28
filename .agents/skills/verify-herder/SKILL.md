---
name: verify-herder
description: Model-check Herder's protected work-order lifecycle (writer slot, protected verification receipt, protected resume refusal) with TLA+. Use before merging any change to src/guard.rs, src/writer_slot.rs, src/runs.rs or src/dispatch.rs that touches protected dispatch, `herder verify --accept-with`, resume, or the Run.launch/attempt fields, or when a protected work order is reported stuck, superseded, or re-verified.
verified_paths:
  - src/guard.rs
  - src/writer_slot.rs
  - src/runs.rs
  - src/dispatch.rs
sync_commit: e13f5493736f53a0da9c40ef6120670b67fee3e3
---

# Verify Herder's protected work-order lifecycle

`formal/run_lifecycle.tla` is a TLA+ model of two protected work orders
(`herder dispatch --accept-with CHECK`) sharing one checkout. TLC explores
every order of dispatches, worker exits and `herder verify --accept-with`
calls, and checks four rules in every reachable state.

## The rules

| Rule | Plain sentence | Harm if it breaks |
| --- | --- | --- |
| `LiveWorkerOwnsCheckout` | At most one protected worker runs in a checkout, and it owns the writer slot. | Two Codex workers write the same checkout; each scope check blames the other's edits. |
| `FinishedWorkKeepsCheckout` | A finished attempt that nobody verified keeps the checkout until it is verified. | A new dispatch buries finished work before anyone checked it. |
| `ReceiptImmutable` | Once saved, a protected verification receipt never changes. | A re-run of the host check rewrites an accepted verdict. |
| `ReceiptCoversCurrentAttempt` | A saved receipt describes the attempt the run is on; a pending resume never moves the run past it. | The run reports an acceptance for work it no longer contains. |

TLC also checks `TypeOK` and that the model never gets stuck before every run
has settled (`NoDeadlock`).

## Run it

```sh
./formal/check.sh
```

It runs the `/statechart` skill's command on the model into a fresh temporary
folder, prints the report, and exits 0 only when every rule holds and none is
left unchecked. A run takes about 2 seconds: 81 distinct states, 168 steps,
and a 16-state chart in `chart.mmd` of the printed folder. The first run
downloads TLC and Java and needs the network. If the statechart command lives
elsewhere on this machine, set `STATECHART=/path/to/statechart`. Set `OUT` to
an empty folder to keep the report somewhere fixed.

Read every result with the `/statechart` skill: it explains the report, the
shortest path printed under each `## <Rule> breaks` heading, and the chart.

## Does a change touch the verified code?

Run `git diff 0980c2386b7285de0f6073a7ae5765bdc300bc9f -- src/guard.rs src/writer_slot.rs src/runs.rs src/dispatch.rs src/domain.rs src/handlers.rs`
(replace the SHA with `sync_commit` above). Each model action names the code it
mirrors in a `src/<file>.rs:<line>` comment. Compare the diff against those:

| Model piece | Code |
| --- | --- |
| `owner` | `writer_slot.rs:11-49` (`Slot::lock`, `owner`, `assign`) |
| `Dispatch` | `dispatch.rs:351-387`: slot lock, `require_available`, publish, `assign`, launch under the run lock |
| `CheckoutAvailable` | `guard.rs:117-146` (`require_available`) |
| `Completed` | `guard.rs:269-283` (`protected_completion`) |
| `VerifyStarts`, `VerifyEnds` | `handlers.rs:131-133`, `guard.rs:222-265` (`verify`) |
| `Resume` | `runs.rs:436-439` (protected resume refusal), `runs.rs:421-550` |
| `LaunchAttempt`, `WorkerConfirmed` | `domain.rs:660-675` (`launch_attempt`, `confirm_identity`) |
| Protected = direct Codex, no worktree | `dispatch/args.rs:108-114` |

A diff that changes none of these lines, nor the order of lock acquisition and
release around them, does not need a model update: run `./formal/check.sh`
and move on.

## A rule breaks: bug or drift?

Replay the shortest path against the real code, one step per action, with the
stub executors that `tests/cases/protected_dispatch.rs` uses. Then:

- **Bug**: the replay reproduces the bad state (for example, a second
  protected dispatch is admitted while the first one's finished turn is
  unverified). Report it with the path in the code's words. Do not weaken the
  rule or the model to make it pass, and do not change product code unless
  asked.
- **Drift**: the replay does not reproduce it, because the code now has a
  guard, lock or state the model lacks, or the model allows a step the code
  cannot take. Fix the model so each action again matches one indivisible step
  in the code, cite the new line numbers, and rerun.
- **Intended change** (for example, protected runs may now resume): update the
  model and, if the promise itself changed, the rule and its sentence above,
  together with the code change.

Move `sync_commit` forward only after you confirm, line by line, that every
`src/...:<line>` citation in `formal/run_lifecycle.tla` and this skill still
describes the code at the new commit, and after `./formal/check.sh` passes
there.

## Prove the check can still fail

Each guard the rules depend on sits on its own line in the model, tagged with
the code it mirrors. Delete one in a scratch copy and the check must fail:

```sh
tag='guard.rs:139-140'   # or runs.rs:436-439, guard.rs:222-224
scratch=$(mktemp -d)
cp formal/run_lifecycle.cfg "$scratch/"
grep -v -F "\\* $tag" formal/run_lifecycle.tla > "$scratch/run_lifecycle.tla"
./formal/check.sh "$scratch/run_lifecycle.tla"   # must exit 1
```

| Removed guard | Rule that breaks | Shortest path |
| --- | --- | --- |
| `guard.rs:139-140` (a finished, unverified owner keeps the slot) | `FinishedWorkKeepsCheckout` | dispatch A, A's turn completes, dispatch B |
| `runs.rs:436-439` (protected resume refused) | `LiveWorkerOwnsCheckout`, `ReceiptCoversCurrentAttempt` | dispatch A (launch fails), dispatch B, resume A |
| `guard.rs:222-224` (verify returns the saved receipt) | `ReceiptImmutable` | dispatch A, verify A, turn completes, checks pass, verify A again, checks fail |

Removing `guard.rs:225-229` (verify rejects a superseded run) or `guard.rs:135`
(no run lock means busy) does not break any rule here. In the model, a
superseded run has always settled without a completed turn, so it could never
earn a receipt, and the model reads worker state directly where the code must
hold the run lock to observe it. Those guards protect against stale recorded
state, which the model leaves out.

## Bounds and assumptions

- Two protected work orders, one checkout; `MaxAttempt = 2`, reachable only if
  a protected resume is allowed.
- The worker's state is known exactly when Herder looks: no executor query
  failure, stale `run.json`, or `Unknown` observation.
- `Launch::Failed`, `Intent::Failed`, `Intent::Stopped` and a Finished run
  without `turn.completed` are one state ("ended"): `require_available` and
  `protected_completion` treat them alike.
- The verdict is pass or fail at random: the scope check and host check are
  not modeled.
- Each command runs while holding the slot lock or run lock as one atomic step;
  the 2-second lock timeouts and the 30-second verify deadline are not modeled.

## Not covered

Ordinary (unprotected) dispatches, which never take the writer slot; matrix
dispatches; request-id replay and claim; `--worktree`; Claude, Vibe and agy
workers; `herder stop` internals and descendant cleanup; deleted run
directories (the "unresolved protected work order" branch, `guard.rs:123-128`);
`herder clean`; liveness beyond `NoDeadlock`.
