use crate::domain::{ClaudeNative, Executor, Intent, Launch, Native, Observation, Run, State, Target, UnknownCause};
use crate::output::{Output, WaitEntry};
use crate::process::ScriptSource;
use crate::runs;
use crate::store::{self, RunId, Store};
use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const WRAP_UP_BRIEF: &str = "Time budget reached. Stop all exploration and edits immediately.\n\
Produce your final report now summarizing: (1) completed work and verified evidence,\n\
(2) current partial findings or file paths inspected, and (3) exact remaining work or blockers.\n";

const VIBE_NATIVE_LIMIT_BUFFER: Duration = Duration::from_secs(10);

// Poll interval ramp: react within 200ms of any change, back off to the 5s steady
// state while nothing moves. Resets to the first step on every observed change.
const WAIT_POLL_RAMP: [Duration; 5] = [
    Duration::from_millis(200),
    Duration::from_millis(500),
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(5),
];

#[derive(Clone, Copy)]
pub(crate) struct SoftDeadline {
    pub soft_after: Duration,
    pub wrap_up: bool,
    pub grace: Duration,
}

enum DeadlinePhase {
    Normal,
    SoftStopSent { hard_deadline: Instant },
    WrapUpRunning { hard_deadline: Instant },
    HardKilled,
}

struct DeadlineContext {
    sd: SoftDeadline,
    started: Instant,
    json_output: bool,
    source: ScriptSource,
}

impl DeadlineContext {
    fn advance(
        &self,
        store: &Store,
        id: &RunId,
        run: &mut Run,
        observation: &mut Observation,
        phase: &mut DeadlinePhase,
    ) {
        if matches!(phase, DeadlinePhase::Normal) {
            if observation.state() == State::Stopped
                && self.sd.wrap_up
                && run.launch.target().executor() == Executor::Vibe
                && run.effective_time_limit().is_some_and(|secs| Duration::from_secs(secs) <= self.sd.soft_after)
                && self.started.elapsed() >= self.sd.soft_after.saturating_sub(Duration::from_secs(2))
            {
                // Vibe exited cleanly on its own native --time-limit during the grace buffer;
                // enter SoftStopSent so the bounded wrap-up turn still runs below.
                *phase = DeadlinePhase::SoftStopSent { hard_deadline: Instant::now() + self.sd.grace };
            } else if matches!(observation.state(), State::Running | State::Blocked) {
                let vibe_buffer = if run.launch.target().executor() == Executor::Vibe
                    && run.effective_time_limit().is_some_and(|secs| Duration::from_secs(secs) <= self.sd.soft_after)
                {
                    VIBE_NATIVE_LIMIT_BUFFER
                } else {
                    Duration::ZERO
                };
                if self.started.elapsed() >= self.sd.soft_after + vibe_buffer {
                    let stop_result = (|| -> Result<Option<Observation>> {
                        let (guard, loaded) = runs::lock_for_mutation(store, id)?;
                        *run = loaded;
                        let current = runs::observe_until(run, Some(&guard.locked), None, self.source);
                        if !matches!(current.state(), State::Running | State::Blocked) {
                            return Ok(Some(current));
                        }
                        if !self.json_output {
                            eprintln!("{id}: soft deadline reached; stopping worker");
                        }
                        Ok(Some(runs::stop_with_source(run, &guard.locked, self.source)?))
                    })();
                    match stop_result {
                        Ok(Some(obs)) => {
                            *observation = obs;
                            if !matches!(observation.state(), State::Finished | State::Failed) {
                                *phase = DeadlinePhase::SoftStopSent { hard_deadline: Instant::now() + self.sd.grace };
                            }
                        }
                        Ok(None) => {}
                        Err(error) => {
                            if !self.json_output {
                                eprintln!("{id}: soft-deadline stop failed: {error:#}");
                            }
                            *phase = DeadlinePhase::SoftStopSent { hard_deadline: Instant::now() + self.sd.grace };
                        }
                    }
                }
            }
        }

        if let DeadlinePhase::SoftStopSent { hard_deadline } = *phase {
            if observation.state() == State::Stopped
                && self.sd.wrap_up
                && run.launch.target().executor() != Executor::Agy
                && run.accept_with.is_none()
                && Instant::now() < hard_deadline
            {
                let wrap_result = (|| -> Result<Option<Observation>> {
                    let (guard, loaded) = runs::lock_for_mutation(store, id)?;
                    *run = loaded;
                    let current = runs::observe_until(run, Some(&guard.locked), None, self.source);
                    if current.state() != State::Stopped {
                        return Ok(Some(current));
                    }
                    let next_attempt = run.attempt.checked_add(1).unwrap_or(run.attempt);
                    let wrapup_path = guard.locked.dir.join(format!("wrapup{next_attempt}.md"));
                    store::atomic(&wrapup_path, WRAP_UP_BRIEF.as_bytes())?;
                    let remaining_grace = hard_deadline.saturating_duration_since(Instant::now()).as_secs().max(1);
                    if !self.json_output {
                        eprintln!("{id}: starting bounded wrap-up attempt {next_attempt} ({remaining_grace}s grace)");
                    }
                    let overrides = runs::ResumeOverrides { time_limit: Some(remaining_grace), ..Default::default() };
                    match runs::resume_with_source(run, &wrapup_path, None, overrides, &guard.locked, self.source) {
                        Ok(obs) => Ok(Some(obs)),
                        Err(error) => {
                            if let Ok(reloaded) = guard.locked.load() {
                                *run = reloaded;
                            }
                            *observation = runs::observe_until(run, Some(&guard.locked), None, self.source);
                            Err(error)
                        }
                    }
                })();
                match wrap_result {
                    Ok(Some(obs)) => {
                        *observation = obs;
                        *phase = DeadlinePhase::WrapUpRunning { hard_deadline };
                    }
                    Ok(None) => {}
                    Err(error) => {
                        if !self.json_output {
                            eprintln!("{id}: wrap-up resume failed: {error:#}");
                        }
                        *phase = if matches!(observation.state(), State::Starting | State::Running | State::Blocked) {
                            DeadlinePhase::WrapUpRunning { hard_deadline }
                        } else {
                            DeadlinePhase::HardKilled
                        };
                    }
                }
            } else if matches!(observation.state(), State::Starting | State::Running | State::Blocked)
                && Instant::now() >= hard_deadline
            {
                self.hard_kill(store, id, run, observation);
                *phase = DeadlinePhase::HardKilled;
            }
        }

        if let DeadlinePhase::WrapUpRunning { hard_deadline } = *phase
            && matches!(observation.state(), State::Starting | State::Running | State::Blocked)
            && Instant::now() >= hard_deadline
        {
            self.hard_kill(store, id, run, observation);
            *phase = DeadlinePhase::HardKilled;
        }
    }

    fn hard_kill(&self, store: &Store, id: &RunId, run: &mut Run, observation: &mut Observation) {
        let result = (|| -> Result<Observation> {
            let (guard, loaded) = runs::lock_for_mutation(store, id)?;
            *run = loaded;
            let current = runs::observe_until(run, Some(&guard.locked), None, self.source);
            if !matches!(current.state(), State::Starting | State::Running | State::Blocked) {
                return Ok(current);
            }
            if !self.json_output {
                eprintln!("{id}: wrap-up grace expired; forcing hard stop");
            }
            let _ = runs::stop_with_source(run, &guard.locked, self.source);
            let _ = crate::scripts::hard_kill_stopped(run);
            let settle_deadline = Instant::now() + Duration::from_millis(500);
            loop {
                let obs = runs::observe_until(run, Some(&guard.locked), None, self.source);
                if matches!(obs.state(), State::Stopped | State::Finished | State::Failed)
                    || Instant::now() >= settle_deadline
                {
                    return Ok(obs);
                }
                std::thread::sleep(Duration::from_millis(25));
            }
        })();
        match result {
            Ok(obs) => *observation = obs,
            Err(error) => {
                if !self.json_output {
                    eprintln!("{id}: hard stop failed: {error:#}");
                }
            }
        }
    }
}

enum WaitRegistration {
    Script { _resume: crate::program_resume::Resume },
    AwaitingClaude(crate::program_resume::Terminal),
    Claude { resume: crate::program_resume::Resume, repo: PathBuf, native: ClaudeNative },
}

fn update_claude_registration(
    registration: &mut Option<WaitRegistration>,
    run: &Run,
    observation: &Observation,
    refreshed: bool,
    dir: &Path,
    eligible: &mut bool,
) -> bool {
    let confirmed = match &run.launch {
        Launch::Launched {
            native: Native::Claude(native @ ClaudeNative { id, session_id, .. }),
            intent: Intent::Running | Intent::Unconfirmed { .. },
        } if !id.is_empty() && !session_id.is_empty() => Some(native),
        _ => None,
    };
    let mut changed = false;
    if let Some(WaitRegistration::Claude { resume, repo, native }) = registration {
        if run.repo != *repo
            || confirmed != Some(native)
            || matches!(observation.cause(), Some(UnknownCause::IdentityMismatch))
        {
            resume.set_eligible(false);
            if *eligible {
                *eligible = false;
                changed = true;
            }
        } else if refreshed && observation.state() == State::Running {
            resume.set_eligible(true);
            if !*eligible {
                *eligible = true;
                changed = true;
            }
        }
    }
    if refreshed
        && observation.state() == State::Running
        && let Some(native) = confirmed
        && matches!(registration, Some(WaitRegistration::AwaitingClaude(_)))
        && let Some(WaitRegistration::AwaitingClaude(terminal)) = registration.take()
    {
        *registration = terminal.register(dir).map(|resume| WaitRegistration::Claude {
            resume,
            repo: run.repo.clone(),
            native: native.clone(),
        });
        if registration.is_some() {
            *eligible = true;
            changed = true;
        }
    }
    changed
}

fn next_sleep(
    base_interval: Duration,
    remaining: Duration,
    soft_deadline: Option<SoftDeadline>,
    phases: &[DeadlinePhase],
    started: Instant,
) -> Duration {
    let mut sleep = base_interval.min(remaining);
    if let Some(sd) = soft_deadline {
        let now = Instant::now();
        for phase in phases {
            match *phase {
                DeadlinePhase::Normal => {
                    let until_soft = sd.soft_after.saturating_sub(started.elapsed());
                    if !until_soft.is_zero() {
                        sleep = sleep.min(until_soft);
                    } else {
                        sleep = sleep.min(Duration::from_millis(200));
                    }
                }
                DeadlinePhase::SoftStopSent { hard_deadline } => {
                    let until_hard = hard_deadline.saturating_duration_since(now);
                    sleep = sleep.min(Duration::from_millis(200)).min(until_hard.max(Duration::from_millis(20)));
                }
                DeadlinePhase::WrapUpRunning { hard_deadline } => {
                    let until_hard = hard_deadline.saturating_duration_since(now);
                    sleep = sleep.min(Duration::from_millis(250)).min(until_hard.max(Duration::from_millis(20)));
                }
                DeadlinePhase::HardKilled => {}
            }
        }
    }
    sleep.min(remaining)
}

/// How one `wait` decides it is done: any or all runs settled, within what budget, with the
/// output shape and the script evidence source it was asked for.
#[derive(Clone, Copy)]
pub(crate) struct WaitOptions {
    pub all: bool,
    pub timeout: u64,
    pub soft_deadline: Option<SoftDeadline>,
    pub json_output: bool,
    pub source: ScriptSource,
}

pub(crate) fn wait(store: &Store, ids: &[RunId], repo: Option<&Path>, options: WaitOptions) -> Result<(Output, i32)> {
    let WaitOptions { all, timeout, soft_deadline, json_output, source } = options;
    // Skip OSC 7577 auto-replay whenever soft_deadline is set so reconnects cannot reset timers.
    let replay = if let [id] = ids
        && repo.is_none()
        && !all
        && !json_output
        && soft_deadline.is_none()
        && timeout == crate::cli::DEFAULT_WAIT_TIMEOUT
        && let Some(terminal) = crate::program_resume::Terminal::open()
    {
        let dir = store.dir(id);
        (|| {
            let canonical = dir.canonicalize().ok()?;
            if canonical.file_name() != dir.file_name() {
                return None;
            }
            let (pinned, _) = Store::from_run_dir(&canonical).ok()?;
            let run = pinned.load(id).ok()?;
            let Some(executor) = crate::scripts::ScriptExecutor::for_executor(run.launch.target().executor()) else {
                return Some((pinned, WaitRegistration::AwaitingClaude(terminal)));
            };
            if source.override_dir().is_some() {
                return None;
            }
            crate::scripts::require_status_tools(source).ok()?;
            executor.status_dir(&run, &canonical).ok()?;
            Some((pinned, WaitRegistration::Script { _resume: terminal.register(&canonical)? }))
        })()
    } else {
        None
    };
    let (pinned, mut registration) = replay.unzip();
    let mut eligible = false;
    let (observed_store, source) = pinned.as_ref().map_or((store, source), |pinned| (pinned, ScriptSource::Embedded));
    let started = Instant::now();
    let timeout = Duration::from_secs(timeout);
    let deadline = if let Some(repo) = repo {
        for id in ids {
            store.load_in_repo(id, repo)?;
        }
        Some(started.checked_add(timeout).context("wait timeout is too large")?)
    } else {
        None
    };
    let max_interval = if repo.is_some() { Duration::from_secs(5).min(timeout / 3) } else { Duration::from_secs(5) };
    let mut ramp = 0usize;
    let mut previous = vec![None; ids.len()];
    let mut reported = vec![None; ids.len()];
    let mut phases: Vec<DeadlinePhase> = (0..ids.len()).map(|_| DeadlinePhase::Normal).collect();
    let deadline_ctx = soft_deadline.map(|sd| DeadlineContext { sd, started, json_output, source });
    loop {
        let mut data = Vec::with_capacity(ids.len());
        let (mut settled, mut finished, mut unknown) = (0, 0, false);
        let mut changed = false;
        for (index, id) in ids.iter().enumerate() {
            // The guard is dropped at the end of this iteration, before sleeping.
            let (locked, mut run) = observed_store.read_for_observation(id, repo, None)?.required()?;
            let mut observation = runs::observe_until(&mut run, locked.as_ref(), deadline, source);
            let refreshed = locked.is_some();
            drop(locked);
            if let Some(ctx) = &deadline_ctx {
                ctx.advance(observed_store, id, &mut run, &mut observation, &mut phases[index]);
            }
            let dir = observed_store.dir(id);
            if matches!(registration, Some(WaitRegistration::AwaitingClaude(_) | WaitRegistration::Claude { .. })) {
                changed |=
                    update_claude_registration(&mut registration, &run, &observation, refreshed, &dir, &mut eligible);
            }
            let state = observation.state();
            if previous[index] != Some(state) {
                changed = true;
                if !json_output {
                    crate::render::wait_progress(&run, state);
                }
                previous[index] = Some(state);
            }
            if !json_output
                && matches!(run.launch.target(), Target::Claude { .. })
                && (state == State::Running || reported[index].is_some())
            {
                let attempt = run.launch_attempt();
                let path = observed_store.run_file(id, &run.launch_report_name());
                if store::nonempty_report_metadata(Path::new(&path)).is_none() {
                    reported[index] = None;
                } else if refreshed
                    && state == State::Running
                    && reported[index] != Some(attempt)
                    && store::report(Path::new(&path)).is_ok_and(|content| content.is_some_and(|text| !text.is_empty()))
                {
                    eprintln!("{id} attempt {attempt}: report available at {}", path.escape_debug());
                    reported[index] = Some(attempt);
                    changed = true;
                }
            }
            settled += usize::from(matches!(state, State::Finished | State::Failed | State::Stopped | State::Blocked));
            finished += usize::from(state == State::Finished);
            unknown |= state == State::Unknown;
            data.push((run, observation, dir, refreshed));
        }
        let met = if all { settled == ids.len() } else { settled > 0 };
        // A status query can time out under load; only an unknown that outlasts the wait is reported.
        let remaining = timeout.saturating_sub(started.elapsed());
        if !met && !remaining.is_zero() {
            let interval = if soft_deadline.is_some() {
                max_interval
            } else {
                ramp = if changed { 0 } else { (ramp + 1).min(WAIT_POLL_RAMP.len() - 1) };
                WAIT_POLL_RAMP[ramp].min(max_interval)
            };
            let sleep = next_sleep(interval, remaining, soft_deadline, &phases, started);
            std::thread::sleep(sleep);
            if deadline.is_none_or(|end| Instant::now() < end) {
                continue;
            }
        }
        let message =
            (!met).then_some(if unknown { "unknown state at timeout: inspect run evidence" } else { "wait timed out" });
        let runs = data
            .into_iter()
            .zip(ids)
            .map(|((run, observation, dir, refreshed), id)| {
                let state = observation.state();
                let progress = (!met && matches!(state, State::Starting | State::Running | State::Unknown))
                    .then(|| crate::progress::last(&run, &observation, &dir, refreshed));
                let report_path = observed_store.run_file(id, &run.report_name());
                let attempt = run.launch_attempt();
                WaitEntry {
                    id: run.id,
                    name: run.name,
                    state,
                    attempt,
                    report_path,
                    progress,
                    rate_limited: observation.rate_limited(),
                    retry_after_seconds: observation.retry_after_seconds(),
                    failure: observation.failure().cloned(),
                }
            })
            .collect();
        return Ok((Output::Wait { runs, message, timed_out: !met }, i32::from(!met || finished != settled)));
    }
}
