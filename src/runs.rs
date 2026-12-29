use crate::{
    claude,
    domain::*,
    process, scripts,
    store::{LockedRun, RunId, Store},
};
use crate::{
    process::ScriptSource,
    scripts::{ScriptExecutor, StopProgress},
};
use anyhow::{Result, bail, ensure};
use std::{
    fs::File,
    path::Path,
    process::Command,
    time::{Duration, Instant},
};

/// Enforces the crate's lock acquisition order (`claude-worker.lock` -> `run.lock`) and
/// reverse drop order (`locked` drops before `_lifecycle` because Rust drops fields in order).
pub struct MutationLock {
    pub locked: LockedRun,
    _lifecycle: Option<File>,
}

pub fn lock_for_mutation(store: &Store, id: &RunId) -> Result<(MutationLock, Run)> {
    let lifecycle = claude::lock_lifecycle(store, id)?;
    let locked = store.lock(id)?;
    let run = locked.load()?;
    Ok((MutationLock { locked, _lifecycle: lifecycle }, run))
}

pub fn launch(run: &mut Run, phase: LaunchPhase<'_>, store: &LockedRun) -> Result<()> {
    launch_with_source(run, phase, store, ScriptSource::Configured)
}

pub fn launch_with_source(
    run: &mut Run,
    phase: LaunchPhase<'_>,
    store: &LockedRun,
    source: ScriptSource,
) -> Result<()> {
    let target = run.launch.target();
    let outcome = match phase {
        LaunchPhase::Initial => match ScriptExecutor::for_executor(target.executor()) {
            Some(executor) => {
                executor.launch(run, &store.dir, LaunchPhase::Initial, source).map(|n| n.map(Native::Script))
            }
            None => claude::launch(run, target.profile(), LaunchPhase::Initial, store).map(|n| Some(Native::Claude(n))),
        },
        LaunchPhase::Resume { previous: Native::Script(previous), delta } => ScriptExecutor::for_script(previous)
            .launch(run, &store.dir, LaunchPhase::Resume { previous, delta }, source)
            .map(|n| n.map(Native::Script)),
        LaunchPhase::Resume { previous: Native::Claude(previous), delta } => {
            claude::launch(run, previous.profile.as_deref(), LaunchPhase::Resume { previous, delta }, store)
                .map(|n| Some(Native::Claude(n)))
        }
    };
    let result = match outcome {
        Ok(Some(native)) => {
            run.confirm_identity(native);
            Ok(())
        }
        Ok(None) => Ok(()),
        Err(error) => {
            let message = format!("{error:#}");
            let remediation = if matches!(run.launch, Launch::Accepted { .. } | Launch::Launched { .. }) {
                "worker accepted; use herder status to observe it; do not relaunch".into()
            } else if let Target::Claude { profile } = &target
                && message.contains("Workspace not trusted")
            {
                let profile =
                    profile.as_ref().map(|p| p.display().to_string()).unwrap_or_else(|| "none (default)".into());
                format!(
                    "open `claude` in {} under profile {profile} once and accept trust",
                    run.source_root().display()
                )
            } else {
                "inspect the executor message and run herder doctor; correct the cause before retrying".into()
            };
            let error = LaunchError { message: message.clone(), remediation: remediation.clone() };
            match &mut run.launch {
                Launch::Accepted { error: recorded, .. } | Launch::PendingResume { error: recorded, .. } => {
                    *recorded = Some(error)
                }
                Launch::Launched { intent, .. } => *intent = Intent::Unconfirmed { error },
                _ => run.launch = Launch::Failed { target, error },
            }
            Err(anyhow::anyhow!("run {}: {message}; {remediation}", run.id))
        }
    };
    store.save(run)?;
    result
}
pub fn observe(run: &mut Run, store: Option<&LockedRun>) -> Observation {
    observe_until(run, store, None, ScriptSource::Configured)
}

pub fn observe_until(
    run: &mut Run,
    store: Option<&LockedRun>,
    deadline: Option<Instant>,
    source: ScriptSource,
) -> Observation {
    observe_with_deadlines(run, store.map(ObservationStore::Write), deadline, deadline, source)
}

pub fn observe_snapshot(run: &mut Run, dir: &Path, deadline: Instant) -> Observation {
    if matches!(run.launch, Launch::PendingResume { previous: Native::Claude(_), .. }) {
        // Claude's existing session can still describe the preceding attempt.
        return Observation::unknown(UnknownCause::Unconfirmed, "Claude resume is awaiting confirmation".into());
    }
    observe_with_deadlines(
        run,
        Some(ObservationStore::Read(dir)),
        Some(deadline),
        Some(deadline),
        ScriptSource::Passive,
    )
}

pub(crate) enum ObservationStore<'a> {
    Read(&'a Path),
    Write(&'a LockedRun),
}

impl ObservationStore<'_> {
    fn dir(&self) -> &Path {
        match self {
            Self::Read(path) => path,
            Self::Write(locked) => &locked.dir,
        }
    }

    fn save(&self, run: &Run) -> Result<()> {
        match self {
            Self::Read(_) => Ok(()),
            Self::Write(locked) => locked.save(run),
        }
    }

    fn confirm_identity(&self, run: &mut Run, native: Native) -> Result<()> {
        // Callers can act on the run even when observation returns unknown.
        let previous = (run.launch.clone(), run.attempt);
        run.confirm_identity(native);
        if let Err(error) = self.save(run) {
            (run.launch, run.attempt) = previous;
            return Err(error.context("could not save worker identity"));
        }
        Ok(())
    }
}

fn observe_with_deadlines(
    run: &mut Run,
    store: Option<ObservationStore<'_>>,
    deadline: Option<Instant>,
    snapshot_deadline: Option<Instant>,
    source: ScriptSource,
) -> Observation {
    let Some(store) = store else {
        let evidence = "run busy: another herder command holds the lock".into();
        return match run.launch.state() {
            State::Unknown => Observation::unknown(UnknownCause::Unconfirmed, evidence),
            state => Observation::known(state, evidence),
        };
    };
    if let Launch::Failed { error, .. } = &run.launch {
        let observed = Observation::known(State::Failed, format!("{}; {}", error.message, error.remediation));
        crate::usage::maybe_record(run, store.dir(), observed.state(), &store);
        return classify_rate_limit(run, store.dir(), observed);
    }
    let result = (|| -> Result<Observation> {
        let dir = store.dir();
        let script = match &run.launch {
            Launch::Launched { native: Native::Script(native), .. } => {
                Some((ScriptExecutor::for_script(native), Some(native)))
            }
            launch => ScriptExecutor::for_executor(launch.target().executor()).map(|executor| (executor, None)),
        };
        let mut observed = match script {
            None => {
                let (observed, native) = claude::query(run, run.launch.target().profile(), deadline)?;
                if matches!(run.launch, Launch::PendingResume { .. }) {
                    return Ok(observed);
                }
                if matches!(run.launch, Launch::Accepted { .. }) {
                    store.confirm_identity(run, Native::Claude(native))?;
                }
                observed
            }
            Some((executor, recorded)) => {
                let survivors = match &run.launch {
                    Launch::Launched { intent: Intent::StopSent { worker: Some(worker), descendants }, .. } => {
                        match scripts::stop_progress(worker, descendants, snapshot_deadline) {
                            StopProgress::PendingWorker(progress) => return Ok(progress),
                            StopProgress::PendingChildren(progress) => Some(progress),
                            StopProgress::Exited => None,
                        }
                    }
                    _ => None,
                };
                let queried = executor.query(run, dir, recorded, deadline, source);
                if let Some(survivors) = survivors {
                    return Ok(survivors);
                }
                let (mut observed, identity) = queried?;
                if let Launch::Launched { intent: intent @ Intent::StopSent { worker: Some(_), .. }, .. } =
                    &mut run.launch
                {
                    *intent = match observed.state() {
                        State::Finished | State::Failed => Intent::Running,
                        State::Unknown => return Ok(observed),
                        _ => {
                            observed = Observation::known(
                                State::Stopped,
                                format!("stopped by herder stop; {}", observed.evidence()),
                            );
                            Intent::Stopped
                        }
                    };
                    store.save(run)?;
                    return Ok(observed);
                }
                let identity = match &run.launch {
                    Launch::PendingResume { previous: Native::Script(ScriptNative::Codex { .. }), .. } => {
                        Some(identity?)
                    }
                    _ => identity.ok(),
                };
                if matches!(run.launch, Launch::Starting { .. } | Launch::PendingResume { .. })
                    && let Some(native) = identity
                {
                    if let Launch::PendingResume { previous: Native::Script(previous), .. } = &run.launch {
                        let (pid, id) = native.process();
                        let (previous_pid, previous_id) = previous.process();
                        let started = match previous {
                            ScriptNative::Codex { thread_id, .. } => {
                                scripts::codex_resume_started(run, dir, thread_id, pid)?
                            }
                            ScriptNative::Vibe { .. } | ScriptNative::Agy { .. } => true,
                        };
                        ensure!(
                            previous_id == id,
                            UnknownError(UnknownCause::IdentityMismatch, "resume identity changed".into())
                        );
                        ensure!(
                            previous_pid != pid,
                            UnknownError(UnknownCause::Unconfirmed, "resume pending; no new pid recorded".into())
                        );
                        if let ScriptNative::Vibe { session_id, .. } = previous {
                            scripts::check_vibe_resume_session(run, dir, session_id, pid)?;
                        }
                        if !started && observed.state() != State::Failed {
                            let evidence =
                                format!("resume pending; waiting for thread.started: {}", observed.evidence());
                            return Ok(if observed.state() == State::Running {
                                Observation::known(State::Starting, evidence)
                            } else {
                                Observation::unknown(UnknownCause::Unconfirmed, evidence)
                            });
                        }
                    }
                    store.confirm_identity(run, Native::Script(native))?;
                }
                observed
            }
        };
        if let Launch::Launched { intent: intent @ Intent::StopSent { .. }, .. } = &mut run.launch {
            if matches!(observed.state(), State::Stopped | State::Finished | State::Failed) {
                *intent = Intent::Stopped;
                store.save(run)?;
            } else {
                observed.prefix_evidence("stop sent; ");
                return Ok(observed);
            }
        }
        if matches!(run.launch, Launch::Launched { intent: Intent::Stopped, .. }) {
            observed.prefix_evidence("stopped by herder stop; ");
        }
        Ok(reconcile(run.launch.state(), observed))
    })();
    let observed = result.unwrap_or_else(|e| {
        Observation::unknown(
            e.downcast_ref::<UnknownError>().map_or(UnknownCause::QueryFailed, |error| error.0),
            format!("recorded={:?}; executor query failed: {e:#}", run.launch.state()),
        )
    });
    crate::usage::maybe_record(run, store.dir(), observed.state(), &store);
    classify_rate_limit(run, store.dir(), observed)
}
pub fn stop(run: &mut Run, store: &LockedRun) -> Result<Observation> {
    stop_with_source(run, store, ScriptSource::Configured)
}

pub fn stop_with_source(run: &mut Run, store: &LockedRun, source: ScriptSource) -> Result<Observation> {
    let observed = observe_until(run, Some(store), None, source);
    ensure!(matches!(observed.state(), State::Running | State::Blocked), "cannot stop: {observed}");
    let script_worker = match &run.launch {
        Launch::PendingResume { previous: Native::Claude(native), .. }
        | Launch::Launched { native: Native::Claude(native), .. } => {
            claude::stop(native.profile.as_deref(), &native.id)?;
            if let Launch::Launched { intent, .. } = &mut run.launch {
                *intent = Intent::StopSent { worker: None, descendants: vec![] };
            }
            store.save(run)?;
            false
        }
        Launch::Launched { native: Native::Script(_), .. } => {
            if !scripts::stop(run, store)? {
                let mut observed = observe_until(run, Some(store), None, source);
                observed
                    .prefix_evidence("Child processes could not be checked because the worker had already exited.\n");
                return Ok(observed);
            }
            true
        }
        _ => bail!("no recorded identity"),
    };
    let mut deadline = Instant::now() + Duration::from_secs(2);
    let escalate_at = deadline - Duration::from_millis(500);
    let mut escalate = matches!(
        &run.launch,
        Launch::Launched { intent: Intent::StopSent { descendants, .. }, .. } if !descendants.is_empty()
    );
    let poll = Duration::from_millis(100);
    loop {
        let until_escalation = escalate_at.saturating_duration_since(Instant::now());
        if escalate && until_escalation <= poll {
            std::thread::sleep(until_escalation);
            scripts::kill_stop_descendants(run)?;
            // Under load the escalation can consume most of the remaining window;
            // guarantee the post-KILL observation at least one second of its own.
            deadline = deadline.max(Instant::now() + Duration::from_secs(1));
            escalate = false;
        }
        let observe_by = if escalate { escalate_at } else { deadline };
        // The wait window controls polling and executor queries, while stop's snapshots need their own budget.
        let mut observed = observe_with_deadlines(
            run,
            Some(ObservationStore::Write(store)),
            script_worker.then_some(observe_by),
            None,
            source,
        );
        if observed.state() == State::Stopped
            || (script_worker && matches!(observed.state(), State::Finished | State::Failed | State::Unknown))
        {
            return Ok(observed);
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !escalate && (remaining.is_zero() || (script_worker && remaining <= poll)) {
            observed.prefix_evidence("stop sent; exit not confirmed: ");
            return Ok(observed);
        }
        let poll_by = if script_worker { observe_by - poll } else { observe_by };
        std::thread::sleep(poll_by.saturating_duration_since(Instant::now()).min(poll));
    }
}
#[derive(Clone, Debug, Default)]
pub struct ResumeOverrides {
    pub time_limit: Option<u64>,
    pub effort: Option<String>,
    pub extra: Option<Vec<String>>,
}

fn validate_resume_overrides(run: &Run, executor: Executor, overrides: ResumeOverrides) -> Result<AttemptOverrides> {
    match executor {
        Executor::Claude => {
            ensure!(
                overrides.effort.is_none() && overrides.extra.is_none(),
                "Claude --resume forks the session when launch flags are passed; start a fresh dispatch or handoff to change effort/extra"
            );
            Ok(AttemptOverrides { effort: None, time_limit_seconds: overrides.time_limit, extra: None })
        }
        Executor::Vibe => {
            ensure!(
                overrides.effort.is_none(),
                "Vibe --thinking applies to new sessions only; start a fresh dispatch to change thinking level"
            );
            Ok(AttemptOverrides { effort: None, time_limit_seconds: overrides.time_limit, extra: overrides.extra })
        }
        Executor::Codex => {
            let extra = if let Some(mut extra) = overrides.extra {
                if run.mode == Some(DispatchMode::Review) {
                    validate_codex_review_extra(&mut extra).map_err(anyhow::Error::msg)?;
                }
                let has_native_effort =
                    codex_config_assignments(&extra).any(|(key, _)| key == "model_reasoning_effort");
                if has_native_effort {
                    ensure!(overrides.effort.is_none(), "--effort conflicts with native effort arguments after --");
                    ensure!(
                        run.requested_effort.is_none(),
                        "--override-extra conflicts with recorded effort; pass --effort instead"
                    );
                }
                Some(extra)
            } else {
                if overrides.effort.is_some()
                    && codex_config_assignments(&run.extra).any(|(key, _)| key == "model_reasoning_effort")
                {
                    bail!(
                        "--effort conflicts with native effort arguments in recorded extra; pass --override-extra to replace them"
                    );
                }
                None
            };
            Ok(AttemptOverrides { effort: overrides.effort, time_limit_seconds: overrides.time_limit, extra })
        }
        Executor::Agy => bail!("agy does not support resume; dispatch a new run"),
    }
}

pub fn resume(
    run: &mut Run,
    delta: &Path,
    request_id: Option<&str>,
    overrides: ResumeOverrides,
    store: &LockedRun,
) -> Result<Observation> {
    resume_with_source(run, delta, request_id, overrides, store, ScriptSource::Configured)
}

pub fn resume_with_source(
    run: &mut Run,
    delta: &Path,
    request_id: Option<&str>,
    overrides: ResumeOverrides,
    store: &LockedRun,
    source: ScriptSource,
) -> Result<Observation> {
    let executor = run.launch.target().executor();
    ensure!(executor != Executor::Agy, "agy does not support resume; dispatch a new run");
    if let Some(id) = request_id {
        validate_request_id(id).map_err(anyhow::Error::msg)?;
    }
    let resolved_overrides = validate_resume_overrides(run, executor, overrides)?;
    let replay_attempt = request_id.and_then(|id| run.request_attempts.get(id).copied());
    ensure!(
        replay_attempt.is_some() || run.accept_with.is_none(),
        "dispatch a fresh keyed work order to continue a protected run"
    );
    let contents = std::fs::read(delta)?;
    if let Some(attempt) = replay_attempt {
        // Known request: a replay returns the recorded run without another launch.
        let input = store.dir.join(format!("input{attempt}.md"));
        ensure!(
            std::fs::read(&input).ok().as_deref() == Some(contents.as_slice()),
            "request id {request_id:?} already owns attempt {attempt} with different brief bytes"
        );
        let recorded_overrides = run.attempt_overrides.get(&attempt).cloned().unwrap_or_default();
        ensure!(
            recorded_overrides == resolved_overrides,
            "request id {request_id:?} already owns attempt {attempt} with different resume overrides"
        );
        return Ok(observe_until(run, Some(store), None, source));
    }
    crate::isolation::require_dispatch_allowed(
        run.source_root(),
        &[crate::isolation::Arm { executor, extra: &run.extra }],
        crate::isolation::Gateway::Recorded(run.claude_gateway.as_deref()),
    )?;
    ensure!(!contents.is_empty(), "delta brief missing or empty");
    let dir = &store.dir;
    let (native, attempt) = if let Launch::PendingResume { previous, attempt, error } = &run.launch
        && (error.is_some() || matches!(previous, Native::Claude(_)))
    {
        let (previous, attempt) = (previous.clone(), *attempt);
        if request_id.is_some() && run.request_attempts.values().any(|a| *a == attempt) {
            bail!(
                "pending attempt {attempt} is reserved by another request id; resolve it with status first, or retry without --request-id to continue the same attempt"
            );
        }
        let settled = |observed: Observation| -> Result<()> {
            ensure!(
                matches!(observed.state(), State::Finished | State::Failed | State::Stopped),
                "cannot retry pending resume: {observed}"
            );
            Ok(())
        };
        match &previous {
            Native::Claude(native) => settled(claude::query(run, native.profile.as_deref(), None)?.0)?,
            Native::Script(native) => {
                let (observed, identity) = ScriptExecutor::for_script(native).query(run, dir, None, None, source)?;
                settled(observed)?;
                let recorded = identity?;
                let (pid, id) = recorded.process();
                ensure!(
                    id == native.process().1,
                    UnknownError(UnknownCause::IdentityMismatch, "resume identity changed".into())
                );
                match native {
                    ScriptNative::Codex { thread_id, .. } => {
                        scripts::codex_resume_started(run, dir, thread_id, pid)?;
                    }
                    ScriptNative::Vibe { session_id, .. } => {
                        scripts::check_vibe_resume_session(run, dir, session_id, pid)?;
                    }
                    ScriptNative::Agy { .. } => {}
                }
            }
        }
        (previous, attempt)
    } else {
        let observed = observe_until(run, Some(store), None, source);
        ensure!(
            matches!(observed.state(), State::Finished | State::Failed | State::Stopped),
            "cannot resume: {observed}"
        );
        let native = run.launch.native().ok_or_else(|| anyhow::anyhow!("no recorded identity to resume"))?;
        if let Native::Script(native) = native {
            scripts::confirm(native, dir)?;
        }
        (native.clone(), run.attempt.checked_add(1).ok_or_else(|| anyhow::anyhow!("attempt overflow"))?)
    };
    let delta = dir.join(format!("input{attempt}.md"));
    if run.request_attempts.values().any(|a| *a == attempt) {
        ensure!(
            std::fs::read(&delta).ok().as_deref() == Some(contents.as_slice()),
            "input for attempt {attempt} is reserved by a request id with different content"
        );
        let recorded_overrides = run.attempt_overrides.get(&attempt).cloned().unwrap_or_default();
        ensure!(
            recorded_overrides == resolved_overrides,
            "attempt {attempt} is reserved by a request id with different resume overrides"
        );
    }
    crate::store::atomic(&delta, &contents)?;
    if let Some(id) = request_id {
        run.request_attempts.insert(id.to_owned(), attempt);
    }
    if resolved_overrides.is_empty() {
        run.attempt_overrides.remove(&attempt);
    } else {
        run.attempt_overrides.insert(attempt, resolved_overrides);
    }
    run.launch = Launch::PendingResume { previous: native.clone(), attempt, error: None };
    run.resume_worker_dir = match &native {
        Native::Script(_) => Some(dir.to_path_buf()),
        Native::Claude(_) => None,
    };
    store.save(run)?;
    launch_with_source(run, LaunchPhase::Resume { previous: &native, delta: &delta }, store, source)?;
    let observed = observe_until(run, Some(store), None, source);
    // The stream can gain its opening event between the launch gate and observation.
    if matches!(native, Native::Script(ScriptNative::Codex { .. }))
        && matches!(run.launch, Launch::PendingResume { .. })
        && matches!(observed.cause(), Some(UnknownCause::IdentityMismatch))
    {
        return Err(UnknownError(UnknownCause::IdentityMismatch, observed.evidence().into()).into());
    }
    Ok(observed)
}
pub fn pane(run: &Run, dir: &Path) -> Result<()> {
    let block = std::env::var("REX_BLOCK")?;
    let mut cmd = Command::new("rex");
    cmd.arg("split");
    if let Ok(session) = std::env::var("REX_SESSION") {
        cmd.args(["-s", &session]);
    }
    cmd.args(["-b", &block, "--focus=false", "--shell=none", "--"]);
    match run.launch.target() {
        Target::Claude { .. } => {
            let Some(Native::Claude(ClaudeNative { id, profile, .. })) = run.launch.native() else {
                bail!("pane requires native identity");
            };
            cmd.arg("env");
            if let Some(p) = profile {
                cmd.arg(format!("CLAUDE_CONFIG_DIR={}", p.display()));
            } else {
                cmd.args(["-u", "CLAUDE_CONFIG_DIR"]);
            }
            cmd.args(["claude", "attach", id]);
        }
        Target::Vibe | Target::Codex | Target::Agy => {
            let exe = std::env::current_exe()?;
            if let Some(skills) = std::env::var_os("HERDER_SKILLS_DIR") {
                cmd.args(["env", "-u", "HERDER_STATE_DIR"]);
                if let Some(root) = std::env::var_os("HERDER_STATE_DIR") {
                    let mut assignment = std::ffi::OsString::from("HERDER_STATE_DIR=");
                    assignment.push(std::path::absolute(Path::new(&root))?);
                    cmd.arg(assignment);
                }
                let mut assignment = std::ffi::OsString::from("HERDER_SKILLS_DIR=");
                assignment.push(std::path::absolute(Path::new(&skills))?);
                cmd.arg(assignment).arg(&exe).arg("wait").arg(&run.id);
            } else {
                let canonical = dir.canonicalize()?;
                ensure!(canonical.file_name() == dir.file_name(), "pane run path changed identity");
                cmd.arg(&exe).args(["wait", "--run-dir"]).arg(canonical);
            }
        }
    }
    process::checked(&mut cmd)?;
    Ok(())
}

/// Rate-limit phrases specific enough that a bare status number never matches them. The HTTP
/// status phrases require a non-digit boundary after `429`, so `HTTP 429` matches and
/// `HTTP status 4290` does not.
const RATE_LIMIT_PHRASES: &[&str] = &["rate_limit_exceeded", "rate limit exceeded", "too many requests"];
const RATE_LIMIT_STATUS_PREFIXES: &[&str] = &["http 429", "http status 429", "status code 429"];
/// Bounded read: stderr logs grow without limit; rate-limit failures sit at the tail.
const RATE_LIMIT_READ_BYTES: u64 = 64 * 1024;
/// A parsed wait hint, never a zero delay and never a promise longer than five minutes.
const WAIT_HINT_SECONDS: std::ops::RangeInclusive<u64> = 1..=300;
const RESET_STAMP_LEAD: &str = "limit resets at:";
const RETRY_AFTER_LEAD: &str = "retry-after:";

/// Record rate-limit evidence from the current attempt's own artifacts on a terminal
/// observation. Anything else leaves `rate_limited` unset, so output stays byte-identical.
fn classify_rate_limit(run: &Run, dir: &Path, mut observed: Observation) -> Observation {
    if !matches!(observed.state(), State::Failed | State::Stopped) {
        return observed;
    }
    let suffix = match run.launch_attempt().get() {
        1 => String::new(),
        attempt => attempt.to_string(),
    };
    let message = std::fs::read(dir.join(format!("out{suffix}/export.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .and_then(|json| json.pointer("/error/message")?.as_str().map(str::to_owned));
    // The limit phrase and its wait hint can land in either artifact, so both are read.
    let artifact = message.into_iter().chain(read_bounded(&dir.join(format!("stderr{suffix}.log"))));
    let evidence: Vec<String> = artifact.collect();
    if !evidence.iter().any(|text| mentions_rate_limit(text)) {
        return observed;
    }
    let hint = evidence.iter().find_map(|text| retry_after_header(text)).or_else(|| reset_hint(&evidence));
    observed.note_rate_limit(hint);
    observed
}

fn mentions_rate_limit(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    if RATE_LIMIT_PHRASES.iter().any(|phrase| lowered.contains(phrase)) {
        return true;
    }
    RATE_LIMIT_STATUS_PREFIXES.iter().any(|prefix| {
        lowered
            .match_indices(prefix)
            .any(|(at, _)| lowered[at + prefix.len()..].chars().next().is_none_or(|next| !next.is_ascii_digit()))
    })
}

/// An explicit `retry-after: <N>` header, the most precise wait hint available. The newest one in
/// the tail wins, so a retry after a later attempt's reset is not shadowed by an older line.
fn retry_after_header(text: &str) -> Option<u64> {
    text.lines().rev().find_map(|line| {
        let at = line.to_ascii_lowercase().find(RETRY_AFTER_LEAD)? + RETRY_AFTER_LEAD.len();
        let digits: String = line[at..].trim_start().chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok().map(bounded_delay)
    })
}

/// Wait hint from a `Limit resets at: YYYY-MM-DD HH:MM:SS UTC` line, clamped to bounds. The newest
/// stamp in the tail wins.
fn reset_hint(evidence: &[String]) -> Option<u64> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    evidence.iter().rev().find_map(|text| {
        text.lines().rev().find_map(|line| {
            let at = line.to_ascii_lowercase().find(RESET_STAMP_LEAD)? + RESET_STAMP_LEAD.len();
            let delay = parse_utc_stamp(&line[at..])?.max(0).unsigned_abs().saturating_sub(now);
            Some(bounded_delay(delay))
        })
    })
}

fn bounded_delay(seconds: u64) -> u64 {
    seconds.clamp(*WAIT_HINT_SECONDS.start(), *WAIT_HINT_SECONDS.end())
}

/// Parse a leading `yyyy-mm-dd hh:mm:ss` followed by whitespace and the zone `utc` (any case) as
/// seconds since the epoch. Trailing punctuation or text such as `.`, `\"}` or `(in 45s)` is
/// ignored, and `utc` must end at a word boundary so `utched` is not a zone.
fn parse_utc_stamp(stamp: &str) -> Option<i64> {
    let stamp = stamp.trim_start();
    let bytes = stamp.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b' '
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let digits: String = stamp.get(..19)?.to_owned();
    let rest = stamp.get(19..)?.trim_start();
    let zone = rest.get(..3)?;
    if !zone.eq_ignore_ascii_case("utc") {
        return None;
    }
    if rest.get(3..).and_then(|tail| tail.chars().next()).is_some_and(char::is_alphanumeric) {
        return None;
    }
    let field = |range: std::ops::Range<usize>| digits.get(range)?.parse::<u32>().ok();
    let date = time::Date::from_calendar_date(
        i32::try_from(field(0..4)?).ok()?,
        time::Month::try_from(u8::try_from(field(5..7)?).ok()?).ok()?,
        u8::try_from(field(8..10)?).ok()?,
    )
    .ok()?;
    let clock = time::Time::from_hms(
        u8::try_from(field(11..13)?).ok()?,
        u8::try_from(field(14..16)?).ok()?,
        u8::try_from(field(17..19)?).ok()?,
    )
    .ok()?;
    Some(date.with_time(clock).assume_utc().unix_timestamp())
}

fn read_bounded(path: &Path) -> Option<String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > RATE_LIMIT_READ_BYTES {
        file.seek(SeekFrom::Start(len - RATE_LIMIT_READ_BYTES)).ok()?;
    }
    let mut bytes = Vec::new();
    file.take(RATE_LIMIT_READ_BYTES).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}
