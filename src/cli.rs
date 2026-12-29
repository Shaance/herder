use crate::{
    domain::{self, DispatchMode, Executor},
    work,
};
use clap::{Args, Parser, Subcommand};
use std::{num::NonZeroU32, path::PathBuf};

pub(crate) const DEFAULT_WAIT_TIMEOUT: u64 = 3600;

#[derive(Parser)]
#[command(
    version,
    about = "Dispatch, track and verify agent workers",
    after_help = "Example: herder doctor --json\nEnvironment: HERDER_STATE_DIR (default ~/.local/state/herder), HERDER_SKILLS_DIR (optional ai-skills-shaped script directory; default embedded), CLAUDE_CONFIG_DIR (Claude profile).\nExit codes: 0 success, 1 operational failure, 2 usage error."
)]
pub(crate) struct Cli {
    #[arg(long, global = true, help = "Emit a stable {ok,data,error} JSON envelope")]
    pub json: bool,
    #[command(subcommand)]
    pub command: Action,
}

#[derive(Subcommand)]
pub(crate) enum Action {
    #[command(hide = true)]
    ClaudeStopHook { dir: PathBuf },
    #[command(hide = true)]
    ClaudeRelease { dir: PathBuf, attempt: NonZeroU32, inode: u64, session: String, hook_pid: u32 },
    #[cfg(target_os = "macos")]
    #[command(about = "Release finished Claude workers idle over an hour during macOS memory pressure")]
    ClaudePressureSweep,
    /// Declare and observe work for a checkout and goal
    #[command(subcommand)]
    Work(work::Command),
    #[command(about = "Show the configured directory, Git checkout, and Herder state directory")]
    Context {
        /// Configured checkout directory
        #[arg(long)]
        repo: PathBuf,
    },
    #[command(
        about = "Check executors, profiles and Rex",
        after_help = "Example: herder doctor --executor claude --profile ~/.claude"
    )]
    Doctor {
        /// Executor to use
        #[arg(long, value_enum)]
        executor: Option<Executor>,
        /// Claude configuration directory (--profile > CLAUDE_CONFIG_DIR > none, Claude default)
        #[arg(long)]
        profile: Option<PathBuf>,
    },
    #[command(
        about = "Lint a brief and launch a recorded worker",
        after_help = "Example: herder dispatch --executor codex --brief /tmp/task.md --repo . --path src/\nKeep brief files outside --repo: untracked briefs inside it fail verify scope.\nExtra arguments go directly to the executor (an isolated claude arm refuses them, and resume there needs the saved pin still listed); Vibe runs are auto-approve only.\nAgy requires --model and rejects --effort and extra arguments.\nCodex extras: --image=<file> and -p <profile> after --; extras are replayed on resume.\nLauncher gate exit 3 leaves the run starting; herder returns 0. Use herder wait to await settlement or status to follow progress. Use --check to keep dispatch running through worker completion and verification."
    )]
    Dispatch {
        #[command(flatten)]
        args: DispatchArgs,
        /// Run this coordinator command in --repo after a single dispatch finishes (repeatable)
        #[arg(long = "check")]
        checks: Vec<String>,
        /// Seconds to wait and verify after launch returns (default: 3600 with --check)
        #[arg(long, requires = "checks", value_parser = clap::value_parser!(u32).range(1..))]
        check_timeout: Option<u32>,
        /// Ignore untracked files matching this glob during baseline scope checks (repeatable, requires --check)
        #[arg(long = "ignore-glob", value_name = "GLOB", requires = "checks", conflicts_with = "accept_with")]
        ignore_globs: Vec<String>,
        /// Disable built-in untracked artifact ignore globs (__pycache__, .pytest_cache, .DS_Store)
        #[arg(long, requires = "checks", conflicts_with = "accept_with")]
        no_default_ignores: bool,
    },
    #[command(
        about = "Hand a plain continuation document to a worker and launch it",
        after_help = "Example: herder handoff --executor claude --brief /tmp/HANDOFF.md --repo . --path src/\nAccepts a plain UTF-8 continuation document instead of a structured brief: its full bytes are snapshotted into the run's input.md behind the standard continuation contract, linted like any brief, and sent to the worker. Missing, empty, whitespace-only or non-UTF-8 documents fail before launch and leave no run record; later edits to the original file cannot change the stored input.\nThis launches a continuation only: it does not transfer hidden conversation, stop another writer, or prove the context was understood. The launch result is launch evidence only. Use --pane for the existing Claude attach functionality when in Rex."
    )]
    Handoff(DispatchArgs),
    #[command(
        about = "List runs with fresh executor status and saved verification results for each attempt shown",
        after_help = "Example: herder ls --goal feature-1 --json"
    )]
    Ls {
        /// Match the exact goal string recorded at dispatch
        #[arg(long)]
        goal: Option<String>,
        /// Only observe runs recorded for this directory
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    #[command(
        about = "Wait for any or all runs to settle",
        after_help = "Example: herder wait 20261101-120000-abcd 20261101-120001-ef01 --all --timeout 60\nSettled states: finished, failed, stopped, blocked. Exits 0 if all settled runs at return are finished.\nExits 1 if a settled run failed, stopped or blocked, or if the wait times out.\nPolls every 5 seconds; final output includes every run and its report path. At timeout, stderr (or JSON progress) shows the last available evidence for each unsettled attempt."
    )]
    Wait {
        /// Run IDs or unique dispatch names. With --repo, only exact run IDs are accepted
        #[arg(required_unless_present = "run_dir", num_args = 1..)]
        runs: Vec<String>,
        /// Observe one exact run by its absolute, canonical directory
        #[arg(long, conflicts_with_all = ["runs", "repo"])]
        run_dir: Option<PathBuf>,
        /// Wait for all runs instead of any run
        #[arg(long)]
        all: bool,
        /// Maximum wait in seconds (default: 3600, or soft-deadline + wrap-up-grace + 15 when --soft-deadline is set)
        #[arg(long)]
        timeout: Option<u64>,
        /// Only observe runs recorded for this directory
        #[arg(long)]
        repo: Option<PathBuf>,
        /// Soft deadline in seconds before signaling the worker to stop and (with --wrap-up) running a bounded wrap-up resume turn
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        soft_deadline: Option<u64>,
        /// Automatically run a bounded wrap-up resume turn after soft-deadline stop to harvest partial findings into finalN.md
        #[arg(long, requires = "soft_deadline")]
        wrap_up: bool,
        /// Grace seconds allowed for graceful stop and the wrap-up resume turn (default: 120)
        #[arg(long, default_value_t = 120, requires = "soft_deadline", value_parser = clap::value_parser!(u64).range(1..))]
        wrap_up_grace: u64,
    },
    #[command(
        about = "Query a run's current executor status",
        after_help = "Example: herder status 20261101-120000-abcd\nStates: starting, running, blocked, finished, failed, stopped, unknown.\nUnknown means unresolved evidence (e.g. an identity mismatch or failed query); inspect evidence before acting."
    )]
    Status {
        /// Run ID or unique dispatch name. With --repo, only an exact run ID is accepted
        run: String,
        /// Show the last N event-stream lines (1-1000), capped at 500 characters each
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u16).range(1..=1000))]
        tail: Option<u16>,
        /// Only observe runs recorded for this directory
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    #[command(
        about = "Read the current attempt's report",
        after_help = "Example: herder report 20261101-120000-abcd\nReads final.md (attempt 1), final2.md, etc. from $HERDER_STATE_DIR/runs/<id>.\nFor Codex, final.md contains the last agent message (codex exec -o).\nThe current attempt is the latest accepted attempt; a pending resume keeps the previous report current."
    )]
    Report {
        /// Run ID or unique dispatch name. With --repo, only an exact run ID is accepted
        run: String,
        /// Only observe runs recorded for this directory
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    #[command(
        about = "Stop the exact recorded worker",
        after_help = "Example: herder stop 20261101-120000-abcd\nClaude uses claude stop. For Vibe, Codex and Agy, Herder confirms the worker identity and sends TERM to the worker's group and its visible descendants.\nSurviving descendants receive KILL after a short grace period. The run stays running until the worker and recorded descendants exit.\nIf exit is still unconfirmed after two seconds, use status to check or repeat stop to signal survivors. A process already reparented to PID 1 before the snapshot can survive. Process start times have one-second resolution, so PID reuse within that window can evade the identity check."
    )]
    Stop {
        /// Run id or unique dispatch name
        run: String,
    },
    #[command(
        about = "Resume an exact session with a delta brief",
        after_help = "Example: herder resume 20261101-120000-abcd --brief /tmp/delta.md --request-id sync-42\nVibe/Codex resume the recorded session with a non-empty delta after finished, failed or stopped.\nClaude stops a settled live session and resumes the same identity with saved options under the recorded profile.\nUse a fresh dispatch to continue an Agy run.\nA failed pending resume can retry the same attempt after terminal executor evidence confirms no live worker;\nrunning/unknown blocks retry and executor restrictions still apply. Gate exit 3 leaves the launch pending for observation.\nResume exits 1 if that observation finds a Codex identity conflict, and otherwise exits 0 after gate exit 3.\n--request-id KEY (1-200 bytes, no control characters) records the request before launch: replaying KEY with\nbyte-identical --brief returns the recorded run without another launch; a different brief under KEY is rejected."
    )]
    Resume {
        /// Run id or unique dispatch name
        run: String,
        /// Brief file to send to the worker
        #[arg(long)]
        brief: PathBuf,
        /// Optional request identity making replays with identical brief bytes return the recorded run
        #[arg(long)]
        request_id: Option<String>,
        /// Override per-attempt wall-clock limit in seconds (passed as native --time-limit on Vibe; pass --soft-deadline to `herder wait` to enforce wall-clock deadlines on all executors, coordinating Vibe's native grace buffer)
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        time_limit: Option<u64>,
        /// Override reasoning effort for this resumed attempt (Codex only; Claude forks on resume flags; Vibe thinking is new-sessions-only)
        #[arg(long, value_name = "LEVEL", value_parser = clap::builder::PossibleValuesParser::new(domain::RESUME_EFFORT_LEVELS))]
        effort: Option<String>,
        /// Replace the recorded executor extra arguments for this resumed attempt using the trailing -- EXTRA arguments
        #[arg(long)]
        override_extra: bool,
        /// Replacement executor arguments (requires --override-extra)
        #[arg(last = true, requires = "override_extra")]
        extra: Vec<String>,
    },
    #[command(
        about = "Record scope and command verification",
        after_help = "Example: herder verify 20261101-120000-abcd --path src/ --check 'cargo test --offline'"
    )]
    Verify {
        /// Exact checkout directory for protected verification
        #[arg(long, requires = "accept_with")]
        repo: Option<PathBuf>,
        /// The host check configured at protected dispatch
        #[arg(long, requires_all = ["repo", "paths"], conflicts_with_all = ["baseline", "checks"])]
        accept_with: Option<PathBuf>,
        /// Replace the recorded scope baseline with this commit revision
        #[arg(long)]
        baseline: Option<String>,
        /// Run id or unique dispatch name
        run: String,
        /// Replace recorded path prefixes for this check (repeatable). Reviews with no paths allow no edits. Protected verification requires the host's allowed prefixes.
        #[arg(long = "path")]
        paths: Vec<String>,
        /// Shell command to verify in the repository (repeatable). When omitted, reuse the latest recorded commands from this run. If it has none, use the latest commands from another run with the same goal and repository, when available.
        #[arg(long = "check")]
        checks: Vec<String>,
        /// Ignore untracked files matching this glob during baseline scope checks (repeatable). Defaults to __pycache__, .pytest_cache, and .DS_Store unless --no-default-ignores is set.
        #[arg(long = "ignore-glob", value_name = "GLOB", conflicts_with = "accept_with")]
        ignore_globs: Vec<String>,
        /// Disable built-in untracked artifact ignore globs (__pycache__, .pytest_cache, .DS_Store)
        #[arg(long, conflicts_with = "accept_with")]
        no_default_ignores: bool,
        /// Maximum seconds for verification scope checks and commands; a timed-out check fails the verification
        #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u64).range(1..), conflicts_with = "accept_with")]
        timeout: Option<u64>,
    },
    #[command(
        about = "Remove a managed worktree created by dispatch --worktree",
        after_help = "Example: herder clean 20261101-120000-abcd\nRefuses active or unconfirmed runs. Preserves run.json, events, and final*.md reports."
    )]
    Clean {
        /// Run id or unique dispatch name
        run: String,
    },
    #[command(
        about = "Reclaim disk space from settled runs and orphan session stores",
        after_help = "Example: herder gc --older-than 7d --keep 50 --dry-run\nDuration units are s, m, h, d and w. A run is eligible only when it is both older than --older-than and outside the newest --keep runs; --keep 0 disables the keep floor.\nThe default pass compacts: it removes out*/session checkpoints of attempts whose usage has settled, stderr*.log of finished runs, a byte-identical brief.md beside input.md, and unreferenced session stores while keeping run.json, final*.md, out*/export.json, input*.md, launch*.log and events*.jsonl.\n--prune-runs deletes whole eligible run directories and their dispatch receipts instead. Attempts that are settling, unknown, running or blocked, active managed worktrees, pending Claude trust entries and runs still named by a writer slot or goal link are never reclaimed, even with --force; a held run.lock is never overridden. --force only waives the orphan age floor for unreferenced session stores and vanished receipts."
    )]
    Gc {
        /// Only consider runs older than this duration (s, m, h, d, w)
        #[arg(long, default_value = "7d", value_name = "DUR", value_parser = crate::gc::parse_duration)]
        older_than: std::time::Duration,
        /// Keep the newest N runs regardless of age (0 disables the floor)
        #[arg(long, default_value_t = 50)]
        keep: usize,
        /// Delete whole eligible run directories and their dispatch request receipts
        #[arg(long)]
        prune_runs: bool,
        /// Report the counts and bytes reclaimed without deleting anything
        #[arg(long)]
        dry_run: bool,
        /// Waive the orphan age floor for unreferenced session stores and vanished receipts
        #[arg(long)]
        force: bool,
    },
}

#[derive(Args, Clone)]
pub(crate) struct DispatchArgs {
    /// Brief mode. A review without --path expects no edits. Reviews use a read-only sandbox for Codex and plan mode for Agy.
    #[arg(long, value_enum, default_value_t = DispatchMode::Direct)]
    pub mode: DispatchMode,
    /// Executor to use
    #[arg(long, value_enum, required_unless_present = "arms", conflicts_with = "arms")]
    pub executor: Option<Executor>,
    /// Repeatable executor:model[@effort] arm for multi-model or cross-executor dispatch
    #[arg(
        long = "arm",
        value_name = "EXECUTOR:MODEL[@EFFORT]",
        conflicts_with_all = ["executor", "model", "effort"]
    )]
    pub arms: Vec<String>,
    /// Brief file to send to the worker
    #[arg(long)]
    pub brief: PathBuf,
    /// Repository directory for the worker
    #[arg(long)]
    pub repo: PathBuf,
    /// Executor model name (passed through unchecked); repeat with --mode review to launch one run per model
    #[arg(long)]
    pub model: Vec<String>,
    /// Requested reasoning effort (Codex/Claude: low..ultra; Vibe: off..max mapped to --thinking)
    #[arg(long, value_name = "LEVEL", value_parser = clap::builder::PossibleValuesParser::new(domain::EFFORT_LEVELS))]
    pub effort: Option<String>,
    /// Optional goal string; ls --goal matches it exactly
    #[arg(long)]
    pub goal: Option<String>,
    /// Worker display name
    #[arg(long)]
    pub name: Option<String>,
    /// Claude configuration directory (--profile > CLAUDE_CONFIG_DIR > none, Claude default)
    #[arg(long)]
    pub profile: Option<PathBuf>,
    #[arg(long, help = "Show worker in Rex. Vibe, Codex and Agy panes use herder wait")]
    pub pane: bool,
    #[arg(
        long = "path",
        help = "Allowed prefix for the post-run Git change audit (repeatable). Verification with paths also requires a checkout change since dispatch."
    )]
    pub paths: Vec<String>,
    /// Reserve one initial dispatch per checkout and request ID
    #[arg(long)]
    pub request_id: Option<String>,
    /// Absolute host check for a protected Codex launch with workspace write access
    #[arg(long, requires_all = ["request_id", "expected_head"])]
    pub accept_with: Option<PathBuf>,
    /// Require the checkout to start at this exact commit
    #[arg(long)]
    pub expected_head: Option<String>,
    /// Require the checkout to be on this branch
    #[arg(long)]
    pub expected_branch: Option<String>,
    /// Launch each worker in a fresh detached Git worktree under $HERDER_STATE_DIR/worktrees/<id>.
    /// Defaults to `from-head` (pins current HEAD of --repo); optionally pass a commit or branch ref.
    #[arg(long, num_args = 0..=1, default_missing_value = "from-head", value_name = "REF")]
    pub worktree: Option<String>,
    /// Do not seed Claude trust for a managed --worktree from a trusted source repo
    /// (default: inherit, so a trusted checkout's worktrees launch without a trust prompt)
    #[arg(long, requires = "worktree")]
    pub no_inherit_trust: bool,
    /// Per-attempt wall-clock limit in seconds (passed as native --time-limit on Vibe; pass --soft-deadline to `herder wait` to enforce wall-clock deadlines on all executors, coordinating Vibe's native grace buffer)
    #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
    pub time_limit: Option<u64>,
    /// Arguments passed to the executor after -- (repeatable)
    #[arg(last = true)]
    pub extra: Vec<String>,
}
