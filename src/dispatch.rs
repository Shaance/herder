mod args;

use self::args::{DispatchPlan, ResolvedArm};
use crate::{
    claude::trust::{self, SeedOutcome},
    cli::DispatchArgs,
    dispatch_request::DispatchRequest,
    domain::*,
    output::{CheckedLaunchVerification, LaunchOutcome, Launched, Output},
    process::{self, ScriptSource},
    runs,
    store::{self, LockedRun, RunId, Store},
    worktree::PendingWorktree,
    writer_slot::Slot,
};
use anyhow::{Context, Result};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{Read, Write},
    num::NonZeroU32,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

struct DispatchSnapshot {
    baseline_commit: Option<String>,
    dirty: BTreeMap<String, Option<String>>,
    staged: Option<BTreeMap<String, StagedState>>,
}

struct StagedRun {
    id: RunId,
    locked: LockedRun,
    lifecycle: Option<File>,
    pending_wt: Option<PendingWorktree>,
    snapshot: DispatchSnapshot,
}

struct DispatchSpec<'a> {
    store: &'a Store,
    repo: PathBuf,
    mode: DispatchMode,
    brief: PathBuf,
    goal: Option<String>,
    name: Option<String>,
    profile: Option<PathBuf>,
    pane: bool,
    paths: Vec<String>,
    expected_head: Option<String>,
    expected_branch: Option<String>,
    worktree: Option<String>,
    no_inherit_trust: bool,
    time_limit: Option<u64>,
    /// The gateway admitted claude arms are pinned to; set by the isolation guard.
    claude_gateway: Option<String>,
}

fn lint_snapshot(bytes: &[u8], mode: &str, repo: &Path, state: &Path) -> Result<()> {
    let state = state.canonicalize().unwrap_or_else(|_| state.to_owned());
    let snapshot = [std::env::temp_dir(), "/tmp".into()]
        .into_iter()
        .filter_map(|dir| dir.canonicalize().ok())
        .filter(|dir| !dir.starts_with(repo) && !dir.starts_with(&state))
        .find_map(|dir| {
            let mut file = tempfile::NamedTempFile::new_in(dir).ok()?;
            file.write_all(bytes).ok()?;
            Some(file)
        })
        .context("write brief lint snapshot outside the checkout and state directory")?;
    process::lint(snapshot.path(), mode)?;
    if let Err(error) = snapshot.close()
        && error.kind() != std::io::ErrorKind::NotFound
    {
        return Err(error).context("remove brief lint snapshot");
    }
    Ok(())
}

fn resolve_target(executor: Executor, profile: &Option<PathBuf>) -> Target {
    match executor {
        Executor::Claude => Target::Claude { profile: profile.clone() },
        Executor::Vibe => Target::Vibe,
        Executor::Codex => Target::Codex,
        Executor::Agy => Target::Agy,
    }
}

fn read_unkeyed_brief(brief: &Path, mode: DispatchMode) -> Result<Vec<u8>> {
    let nonempty_file = |m: fs::Metadata| m.is_file() && m.len() > 0;
    let mut failure = None;
    if fs::metadata(brief).is_ok_and(nonempty_file) {
        // The path can be replaced between the metadata check and open.
        let read = || -> std::io::Result<Option<Vec<u8>>> {
            let mut file = fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(brief)?;
            let mut bytes = Vec::new();
            Ok((file.metadata().is_ok_and(nonempty_file) && file.read_to_end(&mut bytes)? > 0).then_some(bytes))
        };
        match read() {
            Ok(Some(bytes)) => return Ok(bytes),
            Ok(None) => {}
            Err(error) => failure = Some(error),
        }
    }
    // Let the linter describe a brief that cannot be read, as before the snapshot.
    process::lint(brief, mode.as_str())?;
    match failure {
        Some(error) => Err(error).with_context(|| format!("read dispatch brief {}", brief.display())),
        None => anyhow::bail!("brief '{}' must be a regular, nonempty file", brief.display()),
    }
}

fn resolve_worktree_pin(spec: &DispatchSpec<'_>) -> Result<Option<String>> {
    let Some(wt_spec) = &spec.worktree else {
        return Ok(None);
    };
    crate::guard::check_pins(&spec.repo, spec.store, spec.expected_head.as_deref(), spec.expected_branch.as_deref())?;
    Ok(Some(crate::worktree::resolve_pin(&spec.repo, wt_spec)?))
}

fn stage_run(
    spec: &DispatchSpec<'_>,
    bytes: &[u8],
    protected: bool,
    executor: Executor,
    pinned_head: Option<&str>,
) -> Result<StagedRun> {
    let snapshot = if let Some(head) = pinned_head {
        DispatchSnapshot {
            baseline_commit: Some(head.to_owned()),
            dirty: BTreeMap::new(),
            staged: Some(BTreeMap::new()),
        }
    } else {
        let baseline_commit = if !protected {
            process::checked(std::process::Command::new("git").arg("-C").arg(&spec.repo).args(["rev-parse", "HEAD"]))
                .ok()
                .map(|s| s.trim().to_owned())
        } else {
            None
        };
        let mut dirty = BTreeMap::new();
        let staged = if let Some(head) = &baseline_commit {
            for path in crate::verify::dirty_paths(&spec.repo, None)?.all() {
                let hash = crate::verify::content_hash(&spec.repo, &path, None)?;
                dirty.insert(path, hash);
            }
            Some(crate::verify::staged_states(&spec.repo, head, dirty.keys(), None)?)
        } else {
            None
        };
        DispatchSnapshot { baseline_commit, dirty, staged }
    };
    let (id, locked) = spec.store.create()?;
    let lifecycle = if executor == Executor::Claude {
        Some(crate::claude::try_lock_lifecycle(&locked.dir)?.context("new Claude worker is already locked")?)
    } else {
        None
    };
    store::atomic(&locked.dir.join("input.md"), bytes)?;
    let pending_wt =
        pinned_head.map(|head| crate::worktree::create(&spec.repo, spec.store.root(), &id, head)).transpose()?;
    Ok(StagedRun { id, locked, lifecycle, pending_wt, snapshot })
}

impl DispatchSpec<'_> {
    fn build_run(
        &self,
        staged: &StagedRun,
        name: Option<String>,
        arm: &ResolvedArm,
        target: &Target,
        snapshot: DispatchSnapshot,
        accept_with: Option<PathBuf>,
    ) -> Run {
        let (run_repo, worktree) = match &staged.pending_wt {
            Some(wt) => (wt.path().to_path_buf(), WorktreeRecord::managed(self.repo.clone())),
            None => (self.repo.clone(), WorktreeRecord(None)),
        };
        Run {
            name: name.unwrap_or_else(|| staged.id.to_string()),
            id: staged.id.to_string(),
            mode: Some(self.mode),
            model: arm.model.clone(),
            requested_effort: arm.effort.clone(),
            extra: arm.extra.clone(),
            claude_gateway: match target.executor() {
                Executor::Claude => self.claude_gateway.clone(),
                _ => None,
            },
            time_limit_seconds: self.time_limit,
            attempt_overrides: Default::default(),
            repo: run_repo,
            worktree,
            baseline_commit: snapshot.baseline_commit,
            dispatch_dirty: snapshot.dirty,
            dispatch_staged: snapshot.staged,
            brief: self.store.dir(&staged.id).join("input.md"),
            goal: self.goal.clone(),
            launch: Launch::Starting { target: target.clone() },
            attempt: NonZeroU32::MIN,
            resume_worker_dir: None,
            request_attempts: Default::default(),
            authorized_paths: self.paths.clone(),
            accept_with,
            protected_verification: None,
            verifications: vec![],
            created_at: store::timestamp(),
            attempt_usage: vec![],
        }
    }
}

/// Seed Claude trust for a managed worktree from its trusted source repo, recording the
/// store in run.json before `.claude.json` is mutated so `herder clean` can always revoke.
fn seed_claude_trust(run: &mut Run, locked: &LockedRun) {
    let Target::Claude { profile } = run.launch.target() else { return };
    let Some(source_repo) = run.worktree.as_ref().filter(|wt| wt.active).map(|wt| wt.source_repo.clone()) else {
        return;
    };
    run.worktree.set_claude_trust_file(Some(trust::store_path(profile.as_deref())));
    if let Err(error) = locked.save(run) {
        eprintln!("herder: record Claude trust ownership: {error:#}");
        run.worktree.set_claude_trust_file(None);
        return;
    }
    match trust::seed_for_managed_worktree(&locked.root, profile.as_deref(), &source_repo, &run.repo) {
        Ok(SeedOutcome::Seeded(path)) => run.worktree.set_claude_trust_file(Some(path)),
        Ok(SeedOutcome::AlreadyTrusted) => run.worktree.set_claude_trust_file(None),
        Ok(SeedOutcome::NotEligible(reason)) => {
            eprintln!("herder: Claude trust not inherited: {reason}");
            run.worktree.set_claude_trust_file(None);
        }
        Err(error) => {
            eprintln!("herder: seed Claude worktree trust: {error:#}");
            run.worktree.set_claude_trust_file(None);
        }
    }
    let _ = locked.save(run);
}

fn launch_staged(
    mut run: Run,
    locked: &LockedRun,
    mut pending_wt: Option<PendingWorktree>,
    pane: bool,
    inherit_trust: bool,
) -> (Launched, i32) {
    if inherit_trust {
        seed_claude_trust(&mut run, locked);
    }
    let outcome = match runs::launch(&mut run, LaunchPhase::Initial, locked) {
        Err(error) => {
            if matches!(run.launch, Launch::Failed { .. })
                && let Some(wt) = pending_wt.take()
            {
                // Worker never started; clean up the staged worktree and any seeded trust immediately.
                // Keep `worktree_managed` active if removal fails so `herder clean` can retry later.
                if let Some(trust_file) = run.worktree.claude_trust_file().map(Path::to_path_buf) {
                    match trust::revoke_seeded(&locked.root, &trust_file, &run.repo) {
                        Ok(()) => run.worktree.set_claude_trust_file(None),
                        Err(error) => eprintln!("herder: revoke seeded trust: {error:#}; clean retries"),
                    }
                }
                if wt.remove_now().is_ok() {
                    run.worktree.mark_removed();
                }
                let _ = locked.save(&run);
            } else if let Some(mut wt) = pending_wt.take() {
                wt.defuse();
            }
            LaunchOutcome::LaunchFailed(format!("{error:#}"))
        }
        Ok(()) => {
            if let Some(mut wt) = pending_wt.take() {
                wt.defuse();
            }
            if pane {
                match runs::pane(&run, &locked.dir) {
                    Ok(()) => LaunchOutcome::Started,
                    Err(error) => LaunchOutcome::PaneFailed(format!("worker recorded; pane failed: {error:#}")),
                }
            } else {
                LaunchOutcome::Started
            }
        }
    };
    let code = i32::from(!matches!(outcome, LaunchOutcome::Started));
    (Launched { run: Box::new(run), outcome }, code)
}

#[allow(clippy::too_many_arguments)]
fn dispatch_single(
    spec: DispatchSpec<'_>,
    arm: ResolvedArm,
    handoff: bool,
    request_id: Option<String>,
    accept_with: Option<PathBuf>,
    checks: Vec<String>,
    check_timeout: Option<u32>,
    ignores: &crate::verify::ScopeIgnores,
) -> Result<(Output, i32)> {
    if accept_with.is_some() {
        store::require_external_state(&spec.repo, spec.store.root())?;
    }
    let target = resolve_target(arm.executor, &spec.profile);
    let bytes = if handoff {
        // Validate the continuation document before any staging or launch side effect.
        let document = match crate::handoff::document(&spec.brief) {
            Ok(document) => document,
            Err(error) => return Ok((Output::Rejection(format!("{error:#}")), 2)),
        };
        crate::handoff::prompt(spec.mode, &document).into_bytes()
    } else if request_id.is_some() {
        fs::read(&spec.brief).context("read dispatch brief")?
    } else {
        read_unkeyed_brief(&spec.brief, spec.mode)?
    };
    let request = if let Some(key) = &request_id {
        let payload = DispatchPayload {
            mode: spec.mode.as_str(),
            target: &target,
            model: arm.model.as_deref(),
            effort: arm.effort.as_deref(),
            goal: spec.goal.as_deref(),
            name: spec.name.as_deref(),
            extra: &arm.extra,
            paths: &spec.paths,
            accept_with: accept_with.as_deref(),
            expected_head: spec.expected_head.as_deref(),
            expected_branch: spec.expected_branch.as_deref(),
            worktree: spec.worktree.as_deref(),
            no_inherit_trust: spec.no_inherit_trust,
            time_limit: spec.time_limit,
            brief: &bytes,
        };
        let request = DispatchRequest::new(spec.store, &spec.repo, key, &payload)?;
        if let Some(run_id) = request.existing()? {
            return Ok((Output::Replayed { run_id }, 0));
        }
        Some(request)
    } else {
        None
    };
    let accept_with = accept_with.as_deref().map(|path| crate::guard::host_check(&spec.repo, path)).transpose()?;
    lint_snapshot(&bytes, spec.mode.as_str(), &spec.repo, spec.store.root())?;
    let pinned_head = resolve_worktree_pin(&spec)?;
    let mut staged = stage_run(&spec, &bytes, accept_with.is_some(), target.executor(), pinned_head.as_deref())?;
    let slot = accept_with.is_some().then(|| Slot::lock(spec.store, &spec.repo)).transpose()?;
    if let Some(request) = &request
        && let Some(run_id) = request.existing()?
    {
        return Ok((Output::Replayed { run_id }, 0));
    }
    if let Some(slot) = &slot {
        crate::guard::require_available(slot, spec.store, &spec.repo)?;
        crate::guard::require_clean(&spec.repo, &spec.paths)?;
        staged.snapshot.baseline_commit = spec.expected_head.clone();
    }
    if pinned_head.is_none() {
        crate::guard::check_pins(
            &spec.repo,
            spec.store,
            spec.expected_head.as_deref(),
            spec.expected_branch.as_deref(),
        )?;
    }
    let snapshot = std::mem::replace(
        &mut staged.snapshot,
        DispatchSnapshot { baseline_commit: None, dirty: BTreeMap::new(), staged: None },
    );
    let run = spec.build_run(&staged, spec.name.clone(), &arm, &target, snapshot, accept_with);
    let StagedRun { id, mut locked, lifecycle, pending_wt, .. } = staged;
    if let Some(request) = &request
        && let Some(run_id) = request.claim(&mut locked, &run.id)?
    {
        return Ok((Output::Replayed { run_id }, 0));
    }
    spec.store.publish(&mut locked, &run, &spec.store.dir(&id))?;
    if let Some(slot) = slot {
        slot.assign(&run.id)?;
    }
    let (mut launched, code) = launch_staged(run, &locked, pending_wt, spec.pane, !spec.no_inherit_trust);
    // Checked dispatch acquires the published run lock again.
    drop(locked);
    drop(lifecycle);

    if checks.is_empty() {
        return Ok((Output::Launch(launched), code));
    }
    let attempt = launched.run.attempt;
    let result = if matches!(launched.outcome, LaunchOutcome::LaunchFailed(_)) {
        Err(anyhow::anyhow!("worker launch failed"))
    } else {
        let deadline = Instant::now() + Duration::from_secs(check_timeout.unwrap_or(3600).into());
        verify_launched_attempt(spec.store, &id, &mut launched.run, checks, ignores, deadline)
    };
    let (verification, check_code) = match result {
        Ok(verification) => {
            let code = i32::from(matches!(verification.verdict, Verdict::Fail));
            (CheckedLaunchVerification::Verified(verification), code)
        }
        Err(error) => (CheckedLaunchVerification::Skipped { attempt, message: format!("{error:#}") }, 1),
    };
    Ok((Output::CheckedLaunch { launched, verification }, code.max(check_code)))
}

fn dispatch_matrix(spec: DispatchSpec<'_>, arms: Vec<ResolvedArm>) -> Result<(Output, i32)> {
    let bytes = read_unkeyed_brief(&spec.brief, spec.mode)?;
    lint_snapshot(&bytes, spec.mode.as_str(), &spec.repo, spec.store.root())?;
    // Resolve pinned_head ONCE before launching arms so every arm branches from the exact same SHA.
    let pinned_head = resolve_worktree_pin(&spec)?;
    let (mut runs, mut code, mut error) = (vec![], 0, None);
    for arm in arms {
        let arm_label = arm.label.clone();
        let run_name = spec.name.as_ref().map(|base| format!("{base}-{arm_label}"));
        let result = (|| -> Result<_> {
            let target = resolve_target(arm.executor, &spec.profile);
            let mut staged = stage_run(&spec, &bytes, false, target.executor(), pinned_head.as_deref())?;
            let snapshot = std::mem::replace(
                &mut staged.snapshot,
                DispatchSnapshot { baseline_commit: None, dirty: BTreeMap::new(), staged: None },
            );
            let run = spec.build_run(&staged, run_name, &arm, &target, snapshot, None);
            let StagedRun { id, mut locked, lifecycle: _lifecycle, pending_wt, .. } = staged;
            spec.store.publish(&mut locked, &run, &spec.store.dir(&id))?;
            Ok(launch_staged(run, &locked, pending_wt, spec.pane, !spec.no_inherit_trust))
        })();
        match result {
            Ok((launched, one_code)) => {
                runs.push(launched);
                code = code.max(one_code);
            }
            // Earlier runs may already be working, so their ids must still be reported.
            Err(e) => {
                error = Some(format!("{arm_label}: {e:#}"));
                code = 1;
                break;
            }
        }
    }
    Ok((Output::Launches { runs, error }, code))
}

pub(crate) fn dispatch(
    mut args: DispatchArgs,
    store: &Store,
    handoff: bool,
    checks: Vec<String>,
    check_timeout: Option<u32>,
    ignore_globs: Vec<String>,
    no_default_ignores: bool,
) -> Result<(Output, i32)> {
    let plan = match args::validate(&mut args, handoff, &checks) {
        Ok(plan) => plan,
        Err(message) => return Ok((Output::Rejection(message), 2)),
    };
    let ignores = match crate::verify::ScopeIgnores::new(&ignore_globs, no_default_ignores) {
        Ok(ignores) => ignores,
        Err(message) => return Ok((Output::Rejection(message), 2)),
    };
    let DispatchArgs {
        mode,
        brief,
        repo,
        goal,
        name,
        profile,
        pane,
        paths,
        request_id,
        accept_with,
        expected_head,
        expected_branch,
        worktree,
        no_inherit_trust,
        time_limit,
        ..
    } = args;
    let mut spec = DispatchSpec {
        store,
        repo: store::repo(&repo)?,
        mode,
        brief,
        goal,
        name,
        profile,
        pane,
        paths,
        expected_head,
        expected_branch,
        worktree,
        no_inherit_trust,
        time_limit,
        claude_gateway: None,
    };
    let arms: Vec<crate::isolation::Arm<'_>> = match &plan {
        DispatchPlan::Single(arm) => vec![crate::isolation::Arm { executor: arm.executor, extra: &arm.extra }],
        DispatchPlan::Matrix(arms) => {
            arms.iter().map(|arm| crate::isolation::Arm { executor: arm.executor, extra: &arm.extra }).collect()
        }
    };
    if arms.iter().any(|arm| arm.executor == Executor::Claude) {
        spec.profile = process::profile(spec.profile.clone())?;
    }
    spec.claude_gateway = crate::isolation::require_dispatch_allowed(
        &spec.repo,
        &arms,
        crate::isolation::Gateway::Designate(spec.profile.as_deref()),
    )?;
    match plan {
        DispatchPlan::Single(arm) => {
            dispatch_single(spec, arm, handoff, request_id, accept_with, checks, check_timeout, &ignores)
        }
        DispatchPlan::Matrix(arms) => dispatch_matrix(spec, arms),
    }
}

#[derive(Serialize)]
struct DispatchPayload<'a> {
    mode: &'a str,
    target: &'a Target,
    model: Option<&'a str>,
    effort: Option<&'a str>,
    goal: Option<&'a str>,
    name: Option<&'a str>,
    extra: &'a [String],
    paths: &'a [String],
    accept_with: Option<&'a Path>,
    expected_head: Option<&'a str>,
    expected_branch: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    worktree: Option<&'a str>,
    #[serde(skip_serializing_if = "is_false")]
    no_inherit_trust: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    time_limit: Option<u64>,
    brief: &'a [u8],
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn verify_launched_attempt(
    store: &Store,
    id: &RunId,
    dispatched: &mut Run,
    checks: Vec<String>,
    ignores: &crate::verify::ScopeIgnores,
    deadline: Instant,
) -> Result<FreshVerification> {
    let poll_interval = Duration::from_secs(5).min(deadline.saturating_duration_since(Instant::now()) / 3);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        anyhow::ensure!(!remaining.is_zero(), "timed out waiting for the dispatched attempt to finish");
        {
            let lock = store.try_lock(id)?;
            let mut run = store.load(id)?;
            let require_attempt = |run: &Run| {
                anyhow::ensure!(run.launch_attempt() == dispatched.attempt, "the dispatched attempt was superseded");
                Ok(())
            };
            require_attempt(&run)?;
            let observation = runs::observe_until(&mut run, lock.as_ref(), Some(deadline), ScriptSource::Configured);
            require_attempt(&run)?;
            let state = observation.state();
            match state {
                State::Finished => {
                    if run.launch.target().executor() == Executor::Codex {
                        let events = store.dir(id).join(run.launch_events_name());
                        anyhow::ensure!(
                            crate::progress::codex_turn_completed(&events),
                            "Codex completion requires a turn.completed event for the dispatched attempt"
                        );
                    }
                    drop(lock);
                    return crate::verify::run(dispatched, vec![], checks, None, ignores, store, id, Some(deadline));
                }
                State::Failed | State::Stopped | State::Blocked => {
                    anyhow::bail!("worker settled in state {}", state.as_str());
                }
                _ => {}
            }
        }
        std::thread::sleep(poll_interval.min(deadline.saturating_duration_since(Instant::now())));
    }
}
