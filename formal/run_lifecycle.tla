--------------------------- MODULE run_lifecycle ---------------------------
(***************************************************************************)
(* Herder's protected work-order lifecycle on one checkout.               *)
(*                                                                         *)
(* A protected work order is `herder dispatch --accept-with CHECK`: one    *)
(* direct Codex attempt (src/dispatch/args.rs:108-114) that owns the       *)
(* checkout's writer slot (src/writer_slot.rs:11-49) until                 *)
(* `herder verify --accept-with CHECK` saves its protected verification    *)
(* receipt (src/guard.rs:184-266).                                         *)
(*                                                                         *)
(* Each action is one indivisible step in the code: a step that runs while *)
(* holding the slot lock or the run lock is one action.  The worker        *)
(* process is the environment: it can start, finish or end at any time.    *)
(*                                                                         *)
(* Guards that the break tests remove sit on their own line, tagged with   *)
(* the code they mirror, so a scratch copy can delete exactly that line.   *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS
    Runs,        \* protected work orders dispatched to the same checkout
    MaxAttempt   \* bound on Run.attempt, only reachable if a resume is allowed

None == "none"

\* Run.launch, reduced to what require_available and protected_completion read
\* (src/domain.rs:432-461, src/guard.rs:269-283):
\*   idle      not dispatched yet
\*   starting  Launch::Starting, the Codex identity is not confirmed yet
\*   working   Launch::Launched with Intent::Running
\*   resuming  Launch::PendingResume, new attempt awaiting confirmation
\*   finished  State::Finished and events.jsonl ends with turn.completed
\*   ended     State::Failed, State::Stopped, or Finished without turn.completed
Workers  == {"idle", "starting", "working", "resuming", "finished", "ended"}
Live     == {"starting", "working", "resuming"}
Settled  == {"finished", "ended"}
Verdicts == {"pass", "fail"}

\* Run.protected_verification (src/domain.rs:619, src/domain.rs:525-531).
NoReceipt == [attempt |-> 0, verdict |-> "none"]
Receipts  == {NoReceipt} \cup [attempt : 1..MaxAttempt, verdict : Verdicts]

VARIABLES
    owner,     \* writers/<sha256(checkout)>.owner: a run id, or None
    worker,    \* Run.launch of each run, as above
    attempt,   \* Run.attempt: the last confirmed attempt (src/domain.rs:666-667)
    receipt,   \* Run.protected_verification of each run
    verifier,  \* run whose run lock `herder verify` holds after releasing the slot
               \* (src/guard.rs:230-265), or None
    accepted   \* history: the first receipt ever saved for each run

vars == <<owner, worker, attempt, receipt, verifier, accepted>>

TypeOK ==
    /\ owner \in Runs \cup {None}
    /\ worker \in [Runs -> Workers]
    /\ attempt \in [Runs -> 1..MaxAttempt]
    /\ receipt \in [Runs -> Receipts]
    /\ verifier \in Runs \cup {None}
    /\ accepted \in [Runs -> Receipts]

\* Run::launch_attempt (src/domain.rs:660-665): a pending resume already names
\* the next attempt, while Run.attempt stays on the last confirmed one.
LaunchAttempt(r) == IF worker[r] = "resuming" THEN attempt[r] + 1 ELSE attempt[r]

\* protected_completion succeeds (src/guard.rs:269-283).
Completed(r) == LaunchAttempt(r) = 1 /\ worker[r] = "finished"

\* guard::require_available (src/guard.rs:117-146), run under the slot lock.
CheckoutAvailable ==
    IF owner = None THEN TRUE                               \* guard.rs:118
    ELSE \/ receipt[owner] # NoReceipt                      \* guard.rs:131-133
         \/ /\ worker[owner] \in Settled                    \* guard.rs:141-142
            /\ verifier # owner                             \* guard.rs:135
            /\ ~Completed(owner)                            \* guard.rs:139-140

-----------------------------------------------------------------------------

Init ==
    /\ owner = None
    /\ worker = [r \in Runs |-> "idle"]
    /\ attempt = [r \in Runs |-> 1]
    /\ receipt = [r \in Runs |-> NoReceipt]
    /\ verifier = None
    /\ accepted = [r \in Runs |-> NoReceipt]

\* dispatch_single, protected branch (src/dispatch.rs:351-387): under the slot
\* lock it checks availability, publishes the run and assigns the owner; it
\* holds the new run's lock through launch_staged, so nobody observes the run
\* before the launch outcome is saved (Starting, Launched, or Failed via
\* src/runs.rs:87).
Dispatch(r) ==
    /\ worker[r] = "idle"
    /\ CheckoutAvailable
    /\ owner' = r
    /\ \E w \in {"starting", "working", "ended"} : worker' = [worker EXCEPT ![r] = w]
    /\ UNCHANGED <<attempt, receipt, verifier, accepted>>

\* An observation confirms the Codex identity (src/runs.rs:264, src/domain.rs:666-675).
\* For a pending resume this is also when Run.attempt moves to the new attempt.
WorkerConfirmed(r) ==
    /\ worker[r] \in {"starting", "resuming"}
    /\ worker' = [worker EXCEPT ![r] = "working"]
    /\ attempt' = [attempt EXCEPT ![r] = LaunchAttempt(r)]
    /\ UNCHANGED <<owner, receipt, verifier, accepted>>

\* The Codex worker exits: with turn.completed, or failed, or stopped by
\* `herder stop` (src/runs.rs:296-356).
WorkerFinishes(r) ==
    /\ worker[r] = "working"
    /\ worker' = [worker EXCEPT ![r] = "finished"]
    /\ UNCHANGED <<owner, attempt, receipt, verifier, accepted>>

WorkerEnds(r) ==
    /\ worker[r] = "working"
    /\ worker' = [worker EXCEPT ![r] = "ended"]
    /\ UNCHANGED <<owner, attempt, receipt, verifier, accepted>>

\* `herder resume` on a settled run (src/runs.rs:421-550): it records
\* Launch::PendingResume with attempt + 1 and keeps Run.attempt until the new
\* identity is confirmed.  Every run here is protected, and resume_with_source
\* refuses a protected run unless it replays a recorded request id, which
\* returns without launching (src/runs.rs:436-439), so this step never happens.
Resume(r) ==
    /\ FALSE                                                \* runs.rs:436-439
    /\ worker[r] \in Settled
    /\ verifier # r
    /\ attempt[r] < MaxAttempt
    /\ worker' = [worker EXCEPT ![r] = "resuming"]
    /\ UNCHANGED <<owner, attempt, receipt, verifier, accepted>>

\* handle_verify takes the slot lock, then the run lock (src/handlers.rs:131-133);
\* guard::verify returns a saved receipt, rejects a superseded run, then releases
\* the slot and keeps the run lock (src/guard.rs:222-230).  The branches that
\* return without a change are not actions.
VerifyStarts(r) ==
    /\ verifier = None
    /\ worker[r] # "idle"
    /\ receipt[r] = NoReceipt                               \* guard.rs:222-224
    /\ owner = r                                            \* guard.rs:225-229
    /\ verifier' = r
    /\ UNCHANGED <<owner, worker, attempt, receipt, accepted>>

\* guard::verify observes for up to 30s (the worker may settle meanwhile), then
\* saves a receipt only if protected_completion succeeds (src/guard.rs:233-265).
\* The verdict depends on the scope and host checks, so either is possible.
VerifyEnds(r) ==
    /\ verifier = r
    /\ verifier' = None
    /\ IF Completed(r)
       THEN \E v \in Verdicts :
              LET saved == [attempt |-> LaunchAttempt(r), verdict |-> v] IN
              /\ receipt' = [receipt EXCEPT ![r] = saved]
              /\ accepted' = IF accepted[r] = NoReceipt
                             THEN [accepted EXCEPT ![r] = saved] ELSE accepted
       ELSE UNCHANGED <<receipt, accepted>>
    /\ UNCHANGED <<owner, worker, attempt>>

\* Every run has settled and no command is running: nothing is left to do.
Done ==
    /\ \A r \in Runs : worker[r] \in Settled
    /\ verifier = None
    /\ UNCHANGED vars

Next ==
    \/ \E r \in Runs :
          \/ Dispatch(r)
          \/ WorkerConfirmed(r)
          \/ WorkerFinishes(r)
          \/ WorkerEnds(r)
          \/ Resume(r)
          \/ VerifyStarts(r)
          \/ VerifyEnds(r)
    \/ Done

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
(* Rules.  Each is one plain sentence in the verify-herder skill.          *)

\* At most one protected worker runs in a checkout, and it owns the slot.
LiveWorkerOwnsCheckout ==
    \A r \in Runs : worker[r] \in Live => owner = r

\* A finished attempt that nobody verified keeps the checkout, so a new
\* protected dispatch cannot bury its work before it is checked.
FinishedWorkKeepsCheckout ==
    \A r \in Runs : Completed(r) /\ receipt[r] = NoReceipt => owner = r

\* Once saved, a protected verification receipt never changes.
ReceiptImmutable ==
    \A r \in Runs : accepted[r] # NoReceipt => receipt[r] = accepted[r]

\* A saved receipt describes the attempt the run is on: a pending resume never
\* moves the run past its accepted attempt.
ReceiptCoversCurrentAttempt ==
    \A r \in Runs : receipt[r] # NoReceipt => receipt[r].attempt = LaunchAttempt(r)

=============================================================================
