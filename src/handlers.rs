use crate::cli::{Action, DEFAULT_WAIT_TIMEOUT};
use crate::process::{self, ScriptSource};
use crate::store::{self, LockedRun, RunId, ScopedRun, Store};
use crate::{domain::*, output::*, runs, writer_slot::Slot};
use anyhow::Result;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

fn resolve_wait_deadlines(
    timeout: Option<u64>,
    soft_deadline: Option<u64>,
    wrap_up: bool,
    wrap_up_grace: u64,
) -> Result<(u64, Option<crate::wait::SoftDeadline>), String> {
    if let Some(soft) = soft_deadline {
        let effective_timeout = match timeout {
            Some(t) if t <= soft => {
                return Err("--soft-deadline must be less than --timeout".into());
            }
            Some(t) => t,
            None => soft.saturating_add(wrap_up_grace).saturating_add(15),
        };
        Ok((
            effective_timeout,
            Some(crate::wait::SoftDeadline {
                soft_after: std::time::Duration::from_secs(soft),
                wrap_up,
                grace: std::time::Duration::from_secs(wrap_up_grace),
            }),
        ))
    } else {
        Ok((timeout.unwrap_or(DEFAULT_WAIT_TIMEOUT), None))
    }
}

fn read_for_observation(store: &Store, selector: &str, repo: Option<&Path>) -> Result<(RunId, Option<LockedRun>, Run)> {
    let id = store.observation_id(selector, repo.is_some())?;
    let (locked, run) = store.read_for_observation(&id, repo, None)?.required()?;
    Ok((id, locked, run))
}

fn handle_ls(store: &Store, repo: Option<&Path>, goal: Option<&str>) -> Result<(Output, i32)> {
    let mut summary = BTreeMap::<&str, BTreeMap<&str, usize>>::new();
    let mut verification_summary = BTreeMap::<&str, BTreeMap<&str, usize>>::new();
    let mut data = vec![];
    let mut incomplete = false;
    for id in store.runs()? {
        let id = match id {
            Ok(id) => id,
            Err(_) if repo.is_some() => {
                incomplete = true;
                continue;
            }
            Err(run_id) => {
                data.push(ListEntry::Broken { run_id, error: "invalid run id".into() });
                continue;
            }
        };
        let entry = (|| -> Result<_> {
            let (locked, mut run) = match store.read_for_observation(&id, repo, goal)? {
                ScopedRun::Missing => return Ok(None),
                ScopedRun::Unmatched(run) => (None, run),
                ScopedRun::Locked(lock, run) => (Some(lock), run),
            };
            let observation = runs::observe(&mut run, locked.as_ref());
            let executor = run.launch.target().executor().as_str();
            let state = observation.state().as_str();
            *summary.entry(executor).or_default().entry(state).or_default() += 1;
            let observed_attempt = run.launch_attempt();
            let verification = run.observed_verification();
            let counts = verification_summary.entry(verification.kind).or_default();
            *counts.entry(verification.label()).or_default() += 1;
            Ok(Some(ListEntry::Run { run: Box::new(run), observation, observed_attempt, verification }))
        })();
        match entry {
            Ok(entry) => data.extend(entry),
            Err(_) if repo.is_some() => incomplete = true,
            Err(error) => data.push(ListEntry::Broken { run_id: id.to_string(), error: format!("{error:#}") }),
        }
    }
    if incomplete {
        data.push(ListEntry::Incomplete { outcome: "incomplete" });
    }
    Ok((Output::Ls { runs: data, summary, verification_summary }, 0))
}

fn read_event_tail(store: &Store, id: &RunId, run: &Run, count: u16) -> Tail {
    if run.launch.target().executor() == Executor::Claude {
        return Tail::NoStream("tail: none (Claude runs have no herder-recorded event stream)".into());
    }
    let path = store.run_file(id, &run.launch_events_name());
    let executor = run.launch.target().executor();
    match crate::tail::read(Path::new(&path), usize::from(count), executor) {
        Ok(view) => Tail::Lines(view),
        Err(message) => Tail::Unavailable(path, message),
    }
}

/// What a `verify` invocation asks of one run: the selector it named, the prefixes and commands
/// to check, and the protected host check or ordinary baseline override.
struct VerifyCommand {
    run: String,
    paths: Vec<String>,
    checks: Vec<String>,
    baseline: Option<String>,
    accept_with: Option<PathBuf>,
    timeout: Option<u64>,
}

fn handle_verify(
    store: &Store,
    repo: Option<&Path>,
    command: VerifyCommand,
    ignores: &crate::verify::ScopeIgnores,
) -> Result<(Output, i32)> {
    let VerifyCommand { run, paths, checks, baseline, accept_with, timeout } = command;
    if let (Some(repo), Some(check)) = (repo, accept_with) {
        store::require_external_state(repo, store.root())?;
        let slot = Slot::lock(store, repo)?;
        let (_, locked, run) = read_for_observation(store, &run, Some(repo))?;
        return crate::guard::verify(run, locked, &check, &paths, slot)
            .map(|(result, code)| (Output::GuardVerification(result), code));
    }
    let (id, locked, mut run) = read_for_observation(store, &run, repo)?;
    if run.accept_with.is_some() && baseline.is_some() {
        return Ok((Output::Rejection("cannot replace the baseline of a protected run".into()), 2));
    }
    // Validate before observation, which can recover and save executor identity.
    let baseline = if let Some(rev) = baseline {
        let args = ["rev-parse", "--verify", &format!("{rev}^{{commit}}")];
        let commit = process::checked(std::process::Command::new("git").current_dir(&run.repo).args(args))?;
        Some(commit.trim().to_owned())
    } else {
        None
    };
    let observation = runs::observe(&mut run, locked.as_ref());
    let state = observation.state();
    let stop_query_failed = matches!(observation.cause(), Some(UnknownCause::QueryFailed))
        && matches!(run.launch, Launch::Launched { intent: Intent::StopSent { worker: Some(_), .. }, .. });
    if stop_query_failed || matches!(state, State::Starting | State::Running | State::Blocked) {
        return Ok((Output::Message(format!("cannot verify worker in state {}", state.as_str())), 2));
    }
    match run.launch {
        Launch::Starting { .. } | Launch::Accepted { .. } => {
            return Ok((Output::Message("cannot verify an unconfirmed launch".into()), 2));
        }
        Launch::PendingResume { .. } => {
            return Ok((Output::Message("cannot verify a pending resume".into()), 2));
        }
        Launch::Launched { .. } | Launch::Failed { .. } => {}
    }
    if paths.is_empty() && run.authorized_paths.is_empty() && run.mode != Some(DispatchMode::Review) {
        return Ok((Output::Message("verify requires --path when none were recorded at dispatch".into()), 2));
    }
    drop(locked);
    let deadline = timeout.map(crate::verify::VerifyDeadline::command_only_after).transpose()?;
    let request = crate::verify::VerifyRequest { paths, commands: checks, baseline };
    let summary = crate::verify::run_detailed(&mut run, request, ignores, store, &id, deadline)?;
    let code = i32::from(matches!(summary.fresh.verdict, Verdict::Fail));
    let locked = store.try_lock(&id)?;
    let mut run = store.load(&id)?;
    let observation = runs::observe(&mut run, locked.as_ref());
    Ok((Output::Run { run: Box::new(run), observation, detail: RunDetail::Verify(summary) }, code))
}

fn handle_clean(store: &Store, selector: &str) -> Result<(Output, i32)> {
    let id = store.resolve(selector)?;
    let (guard, mut run) = runs::lock_for_mutation(store, &id)?;
    let Some(wt) = run.worktree.as_ref().cloned() else {
        return Ok((Output::Message(format!("run {} does not have a managed worktree", run.id)), 2));
    };
    let observation = runs::observe(&mut run, Some(&guard.locked));
    if !wt.active && wt.claude_trust_file.is_none() {
        return Ok((Output::Run { run: Box::new(run), observation, detail: RunDetail::Clean { removed: false } }, 0));
    }
    if wt.active && matches!(observation.state(), State::Starting | State::Running | State::Blocked | State::Unknown) {
        return Ok((
            Output::Message(format!(
                "cannot clean worktree for run {} in state {}; stop it or wait for it to settle first",
                run.id,
                observation.state().as_str()
            )),
            2,
        ));
    }
    if wt.active {
        crate::worktree::remove(&wt.source_repo, &run.repo)?;
        run.worktree.mark_removed();
        guard.locked.save(&run)?;
    }
    if let Some(trust_file) = wt.claude_trust_file.clone() {
        // Revocation retries on every clean until it succeeds; a failure keeps the
        // ownership recorded and fails the command so cleanup is never reported done.
        crate::claude::trust::revoke_seeded(store.root(), &trust_file, &run.repo)?;
        run.worktree.set_claude_trust_file(None);
        guard.locked.save(&run)?;
    }
    Ok((Output::Run { run: Box::new(run), observation, detail: RunDetail::Clean { removed: wt.active } }, 0))
}

pub fn handle(action: Action, json_output: bool) -> Result<(Output, i32)> {
    if let Action::Wait { run_dir: Some(dir), all, timeout, soft_deadline, wrap_up, wrap_up_grace, .. } = &action {
        let (effective_timeout, soft) = match resolve_wait_deadlines(*timeout, *soft_deadline, *wrap_up, *wrap_up_grace)
        {
            Ok(resolved) => resolved,
            Err(message) => return Ok((Output::Rejection(message), 2)),
        };
        let (store, id) = Store::from_run_dir(dir)?;
        let run = store.load(&id)?;
        if !matches!(run.launch, Launch::Failed { .. }) && !matches!(run.launch.target(), Target::Claude { .. }) {
            crate::scripts::require_status_tools(ScriptSource::Embedded)?;
        }
        let options = crate::wait::WaitOptions {
            all: *all,
            timeout: effective_timeout,
            soft_deadline: soft,
            json_output,
            source: ScriptSource::Embedded,
        };
        return crate::wait::wait(&store, &[id], None, options);
    }
    let store = Store::new()?;
    let scope = match &action {
        Action::Wait { repo, .. }
        | Action::Status { repo, .. }
        | Action::Report { repo, .. }
        | Action::Ls { repo, .. }
        | Action::Verify { repo, .. } => repo.as_deref().map(store::directory).transpose()?,
        _ => None,
    };
    let repo = scope.as_deref();
    let (run, observation, detail, code) = match action {
        Action::Work(command) => return crate::work::handle(&store, command),
        Action::ClaudeStopHook { dir } => {
            if let Err(error) = crate::claude::stop_hook(&dir) {
                eprintln!("Claude report hook: {error:#}");
            }
            std::process::exit(0);
        }
        Action::ClaudeRelease { dir, attempt, inode, session, hook_pid } => {
            crate::claude::release::after_report(&dir, attempt, inode, &session, hook_pid)?;
            return Ok((Output::Message(String::new()), 0));
        }
        #[cfg(target_os = "macos")]
        Action::ClaudePressureSweep => {
            let released = crate::claude::release::pressure_sweep(&store)?;
            return Ok((Output::Message(format!("Released {released} Claude workers")), 0));
        }
        Action::Doctor { executor, profile } => {
            return crate::doctor::run(executor, profile).map(|(doctor, code)| (Output::Doctor(doctor), code));
        }
        Action::Context { repo } => {
            return crate::context::read(&repo, store.root_text()).map(|context| (Output::Context(context), 0));
        }
        Action::Dispatch { args, checks, check_timeout, ignore_globs, no_default_ignores } => {
            return crate::dispatch::dispatch(
                args,
                &store,
                false,
                checks,
                check_timeout,
                ignore_globs,
                no_default_ignores,
            );
        }
        Action::Handoff(args) => return crate::dispatch::dispatch(args, &store, true, vec![], None, vec![], false),
        Action::Wait { runs, all, timeout, soft_deadline, wrap_up, wrap_up_grace, .. } => {
            let (effective_timeout, soft) = match resolve_wait_deadlines(timeout, soft_deadline, wrap_up, wrap_up_grace)
            {
                Ok(resolved) => resolved,
                Err(message) => return Ok((Output::Rejection(message), 2)),
            };
            if repo.is_some() && effective_timeout == 0 {
                return Ok((Output::Rejection("wait --repo requires a nonzero --timeout".into()), 2));
            }
            let ids = runs.iter().map(|id| store.observation_id(id, repo.is_some())).collect::<Result<Vec<_>>>()?;
            let options = crate::wait::WaitOptions {
                all,
                timeout: effective_timeout,
                soft_deadline: soft,
                json_output,
                source: ScriptSource::Configured,
            };
            return crate::wait::wait(&store, &ids, repo, options);
        }
        Action::Ls { goal, .. } => return handle_ls(&store, repo, goal.as_deref()),
        Action::Status { run, tail, .. } => {
            let (id, locked, mut run) = read_for_observation(&store, &run, repo)?;
            let dir = store.dir(&id);
            let refreshed = locked.is_some();
            let observation = runs::observe(&mut run, locked.as_ref());
            let progress = crate::progress::last(&run, &observation, &dir, refreshed);
            let tail = tail.map(|count| read_event_tail(&store, &id, &run, count));
            (run, observation, RunDetail::Status { dir, tail, progress }, 0)
        }
        Action::Report { run, .. } => {
            let (id, locked, mut run) = read_for_observation(&store, &run, repo)?;
            let observation = runs::observe(&mut run, locked.as_ref());
            let path = store.run_file(&id, &run.report_name());
            let content = store::report(Path::new(&path))?;
            let code = i32::from(content.is_none());
            (run, observation, RunDetail::Report { path, content }, code)
        }
        Action::Stop { run } => {
            let id = store.resolve(&run)?;
            let (guard, mut run) = runs::lock_for_mutation(&store, &id)?;
            // Preserve identity recovery before stop checks the current executor state.
            runs::observe(&mut run, Some(&guard.locked));
            let observation = runs::stop(&mut run, &guard.locked)?;
            (run, observation, RunDetail::Stop, 0)
        }
        Action::Resume { run, brief, request_id, time_limit, effort, override_extra, extra } => {
            let id = store.resolve(&run)?;
            let (guard, mut run) = runs::lock_for_mutation(&store, &id)?;
            let overrides = runs::ResumeOverrides { time_limit, effort, extra: override_extra.then_some(extra) };
            let observation = runs::resume(&mut run, &brief, request_id.as_deref(), overrides, &guard.locked)?;
            (run, observation, RunDetail::Resume, 0)
        }
        Action::Verify {
            run, paths, checks, baseline, accept_with, ignore_globs, no_default_ignores, timeout, ..
        } => {
            let ignores = match crate::verify::ScopeIgnores::new(&ignore_globs, no_default_ignores) {
                Ok(ignores) => ignores,
                Err(message) => return Ok((Output::Rejection(message), 2)),
            };
            let command = VerifyCommand { run, paths, checks, baseline, accept_with, timeout };
            return handle_verify(&store, repo, command, &ignores);
        }
        Action::Clean { run } => return handle_clean(&store, &run),
        Action::Gc { older_than, keep, prune_runs, dry_run, force } => {
            let report = crate::gc::run(&store, &crate::gc::Options { older_than, keep, prune_runs, dry_run, force })?;
            let code = i32::from(!report.errors.is_empty());
            return Ok((Output::Gc(report), code));
        }
    };
    Ok((Output::Run { run: Box::new(run), observation, detail }, code))
}
