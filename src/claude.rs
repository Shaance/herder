use crate::{
    domain::{
        ClaudeNative, Executor, Launch, LaunchPhase, Native, Observation, Run, State, UnknownCause, UnknownError,
    },
    process::{self, output},
    store::{self, LockedRun, RunId, Store},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use std::{
    fs,
    io::{self, Write},
    os::unix::fs::MetadataExt,
    path::Path,
    process::Command,
    thread,
    time::{Duration, Instant},
};

pub mod release;
pub mod trust;

/// Provider and transport switches that route Claude Code away from the base URL.
/// A pinned launch sets each to "" in herder's `--settings` env, which cancels any
/// settings-file value, and drops it from the child environment, because a shell
/// value can outrank CLI settings (`CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST` does).
const NEUTRALIZED_ENV: &[&str] = &[
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_GATEWAY",
    "ANTHROPIC_UNIX_SOCKET",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
];

fn command(profile: Option<&Path>) -> Command {
    let mut cmd = Command::new("claude");
    if let Some(p) = profile {
        cmd.env("CLAUDE_CONFIG_DIR", p);
    } else {
        cmd.env_remove("CLAUDE_CONFIG_DIR");
    }
    cmd
}
// Job control is profile-wide. The recorded checkout can be gone while a worker still lives.
const JOB_CONTROL_DIR: &str = "/";
fn job_control(profile: Option<&Path>) -> Command {
    let mut cmd = command(profile);
    cmd.current_dir(JOB_CONTROL_DIR);
    cmd
}
pub fn stop(profile: Option<&Path>, id: &str) -> Result<()> {
    process::checked(job_control(profile).args(["stop", id]))?;
    Ok(())
}
// `claude agents` also lists interactive sessions, which carry no short id; only background ones are workers.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Listed {
    Background(Agent),
    #[serde(other)]
    Other,
}
/// The registry status `claude agents` reports for a live entry. Anything else is kept verbatim so
/// evidence stays byte-identical and a future status still counts as live.
#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(from = "String")]
enum WorkerStatus {
    Busy,
    Idle,
    Other(String),
}
impl From<String> for WorkerStatus {
    fn from(raw: String) -> Self {
        match raw.as_str() {
            "busy" => Self::Busy,
            "idle" => Self::Idle,
            _ => Self::Other(raw),
        }
    }
}
impl WorkerStatus {
    fn as_str(&self) -> &str {
        match self {
            Self::Busy => "busy",
            Self::Idle => "idle",
            Self::Other(raw) => raw,
        }
    }
}

/// The lifecycle phase `claude agents` reports, resolved once here so no caller re-matches the raw
/// string. An unrecognised phase keeps its text and never counts as a settled or live verdict.
#[derive(Clone, Deserialize, PartialEq, Eq)]
#[serde(from = "String")]
enum AgentPhase {
    Working,
    Done,
    Failed,
    Stopped,
    Exited,
    Blocked,
    WaitingForPermission,
    Unrecognized(String),
}
impl From<String> for AgentPhase {
    fn from(raw: String) -> Self {
        match raw.as_str() {
            "working" => Self::Working,
            "done" => Self::Done,
            "failed" => Self::Failed,
            "stopped" => Self::Stopped,
            "exited" => Self::Exited,
            "blocked" => Self::Blocked,
            "waiting_for_permission" => Self::WaitingForPermission,
            _ => Self::Unrecognized(raw),
        }
    }
}
impl AgentPhase {
    fn as_str(&self) -> &str {
        match self {
            Self::Working => "working",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Exited => "exited",
            Self::Blocked => "blocked",
            Self::WaitingForPermission => "waiting_for_permission",
            Self::Unrecognized(raw) => raw,
        }
    }
    /// A phase the registry has already ended, which is the only kind a resume may start from.
    fn ended(&self) -> bool {
        matches!(self, Self::Done | Self::Failed | Self::Stopped | Self::Exited)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Agent {
    id: String,
    session_id: String,
    cwd: String,
    status: Option<WorkerStatus>,
    pid: Option<u32>,
    state: AgentPhase,
}
impl Agent {
    /// The worker state this entry reports, or `None` when the phase and status pair describe no
    /// lifecycle fact any query recognises.
    fn observed_state(&self) -> Option<State> {
        match (&self.state, &self.status) {
            (AgentPhase::Failed, _) => Some(State::Failed),
            (AgentPhase::Done, _) => Some(State::Finished),
            (AgentPhase::Stopped | AgentPhase::Exited, _) => Some(State::Stopped),
            (AgentPhase::Blocked | AgentPhase::WaitingForPermission, _) => Some(State::Blocked),
            (_, Some(WorkerStatus::Busy)) | (AgentPhase::Working, Some(WorkerStatus::Idle) | None) => {
                Some(State::Running)
            }
            (AgentPhase::Working | AgentPhase::Unrecognized(_), Some(WorkerStatus::Idle | WorkerStatus::Other(_))) => {
                None
            }
            (AgentPhase::Unrecognized(_), None) => None,
        }
    }
    /// The registry still lists this worker, so stop must clear the entry before a resume.
    fn listed(&self) -> bool {
        self.status.is_some()
    }
    /// A prompt has reached the worker. A resume only accepts the busy status or an active
    /// `working` phase, since a resumed session can still list its previous terminal phase.
    fn started(&self, resumed: bool) -> bool {
        self.status.as_ref() == Some(&WorkerStatus::Busy)
            || if resumed { matches!(self.state, AgentPhase::Working) } else { matches!(self.state, AgentPhase::Done) }
    }
}
fn agents(profile: Option<&Path>, deadline: Option<Instant>) -> Result<Vec<Agent>> {
    let (stdout, _) = process::query(job_control(profile).args(["agents", "--json", "--all"]), deadline)?;
    let listed: Vec<Listed> = serde_json::from_str(&stdout)?;
    Ok(listed.into_iter().filter_map(|l| if let Listed::Background(a) = l { Some(a) } else { None }).collect())
}
pub fn stop_hook(dir: &Path) -> Result<()> {
    #[derive(Deserialize)]
    struct Reply {
        last_assistant_message: Option<String>,
        session_id: Option<String>,
        #[serde(default)]
        background_tasks: serde_json::Value,
        #[serde(default)]
        session_crons: serde_json::Value,
    }
    let reply: Reply = serde_json::from_reader(io::stdin().lock())?;
    if let Some(message) = reply.last_assistant_message.filter(|s| !s.is_empty()) {
        // Launch holds run.lock and may be waiting for this report. run.json is published atomically.
        let run = store::load(dir)?;
        let session = match &run.launch {
            Launch::Launched { native, .. } | Launch::PendingResume { previous: native, .. } => match native {
                Native::Claude(ClaudeNative { session_id, .. }) => Some(session_id),
                Native::Script(_) => return Ok(()),
            },
            _ => None,
        };
        if let Some(actual) = &reply.session_id
            && session.is_some_and(|recorded| recorded != actual)
        {
            return Ok(());
        }
        let mut temp = tempfile::NamedTempFile::new_in(dir)?;
        temp.write_all(message.as_bytes())?;
        temp.as_file().sync_all()?;
        let inode = temp.as_file().metadata()?.ino();
        temp.persist(dir.join(run.launch_report_name()))?;
        fs::File::open(dir)?.sync_all()?;
        if let Some(session) = reply.session_id.filter(|s| !s.is_empty())
            && reply.background_tasks.as_array().is_some_and(Vec::is_empty)
            && reply.session_crons.as_array().is_some_and(Vec::is_empty)
        {
            release::after_hook(dir, run.launch_attempt(), inode, &session)?;
        }
    }
    Ok(())
}

pub fn launch(
    run: &mut Run,
    profile: Option<&Path>,
    phase: LaunchPhase<'_, ClaudeNative>,
    store: &LockedRun,
) -> Result<ClaudeNative> {
    let dir = &store.dir;
    let report = dir.join(run.launch_report_name());
    let (previous, brief) = match phase {
        LaunchPhase::Initial => (None, run.brief.as_path()),
        LaunchPhase::Resume { previous, delta } => (Some(previous), delta),
    };
    let prompt = format!("{}\n\nYour last reply is your final report.\n", fs::read_to_string(brief)?);
    let mut cmd = command(profile);
    cmd.env("PYTHONDONTWRITEBYTECODE", "1").current_dir(&run.repo).arg("--bg");
    if let Some(pin) = run.claude_gateway.as_deref() {
        for name in NEUTRALIZED_ENV {
            cmd.env_remove(name);
        }
        cmd.env("ANTHROPIC_BASE_URL", pin);
    }
    if let Some(ClaudeNative { id, session_id, .. }) = previous {
        let (_, a) = identity(run, previous, profile, None)?;
        ensure!(a.state.ended(), "cannot resume active Claude session");
        if a.listed() {
            stop(profile, id)?;
        }
        if let Some(pid) = a.pid {
            wait_for_exit(id, pid)?;
        }
        if a.listed() {
            ensure!(
                !identity(run, previous, profile, None)?.1.listed(),
                "Claude session {id} is still live after stop"
            );
        }
        // Saved options must be used: passing any launch flags makes Claude fork the session.
        cmd.arg("--resume").arg(session_id).arg(prompt);
    } else {
        let quote = |p: &Path| -> Result<String> {
            Ok(format!("'{}'", p.to_str().context("Claude hook path must be UTF-8")?.replace('\'', "'\\''")))
        };
        let hook = format!("{} claude-stop-hook {} || :", quote(&std::env::current_exe()?)?, quote(dir)?);
        let mut settings = serde_json::json!({
            "worktree": {"bgIsolation": "none"},
            "hooks": {"Stop": [{"hooks": [{"type": "command", "command": hook}]}]}
        });
        if let Some(pin) = run.claude_gateway.as_deref() {
            let mut env = serde_json::Map::new();
            env.insert("ANTHROPIC_BASE_URL".into(), pin.into());
            for name in NEUTRALIZED_ENV {
                env.insert((*name).into(), "".into());
            }
            settings["env"] = serde_json::Value::Object(env);
        }
        cmd.arg(prompt).arg("-n").arg(&run.name).arg("--settings").arg(settings.to_string());
        if let Some(m) = &run.model {
            cmd.arg("--model").arg(m);
        }
        if let Some(effort) = &run.requested_effort {
            cmd.arg("--effort").arg(effort);
        }
        cmd.args(&run.extra);
    }
    let report_before = fs::metadata(&report).and_then(|m| m.modified()).ok();
    // Concurrent `claude --bg` launches can SIGKILL a session (seen on 2.1.327, 2026-11-18).
    // Remove this lock once two simultaneous `claude --bg` launches both survive.
    let path = store.root.join("claude-launch.lock");
    let launch_lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    launch_lock.lock().with_context(|| format!("lock {}", path.display()))?;
    let (code, text) = output(&mut cmd)?;
    let backgrounded = text
        .lines()
        .find(|l| l.contains("backgrounded"))
        .and_then(|l| l.split('·').nth(1))
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(ClaudeNative { id, .. }) = previous {
        let notices: Vec<_> = text
            .lines()
            .filter(|l| l.starts_with("note:"))
            .filter_map(|l| l.split_once("started a copy as").map(|(_, token)| token.trim_start()))
            .collect();
        let mut unparsed = false;
        let parsed = notices.iter().map(|token| {
            let end = token.find(|c: char| !matches!(c, '0'..='9' | 'a'..='f')).unwrap_or(token.len());
            unparsed |= end == 0;
            &token[..end]
        });
        let mut copies = Vec::new();
        for candidate in parsed.chain(backgrounded).filter(|s| !s.is_empty()) {
            if candidate != id && !copies.contains(&candidate) {
                copies.push(candidate);
            }
        }
        let mut failures = Vec::new();
        for copy_id in &copies {
            if let Err(e) = stop(profile, copy_id) {
                failures.push(format!("{copy_id}: {e}"));
            }
        }
        ensure!(
            !unparsed,
            "Claude resume created a copy; no copy id could be parsed; the copy must be stopped manually{}; {text}",
            if failures.is_empty() { String::new() } else { format!("; cleanup failures: {}", failures.join("; ")) }
        );
        ensure!(
            notices.is_empty() && copies.is_empty(),
            "Claude resume created a copy; refused identity change; cleanup failures: {}; {text}",
            failures.join("; ")
        );
    }
    ensure!(
        code == Some(0) && !text.contains("idle — send a prompt") && !text.contains("Workspace not trusted"),
        "{text}"
    );
    let id = backgrounded.ok_or_else(|| anyhow::anyhow!("missing background id: {text}"))?;
    if previous.is_none() {
        run.launch = Launch::Accepted { id: id.into(), profile: profile.map(Path::to_path_buf), error: None };
        store.save(run)?;
    }
    // A new background session reports idle for a moment before it starts working; give it the launch window.
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut confirmed = previous.cloned();
    loop {
        let (native, a) = identity(run, confirmed.as_ref(), profile, None)?;
        if matches!(run.launch, Launch::Accepted { .. }) {
            run.confirm_identity(Native::Claude(native.clone()));
        }
        let started = a.started(previous.is_some())
            || if previous.is_some() {
                fs::metadata(&report)
                    .and_then(|m| m.modified())
                    .ok()
                    .is_some_and(|now| report_before.is_none_or(|before| now > before))
            } else {
                report.exists()
            };
        ensure!(
            started || Instant::now() < deadline,
            "background session {id} stayed idle for 30s with no report: {text}"
        );
        if started {
            return Ok(native);
        }
        confirmed = Some(native);
        thread::sleep(Duration::from_secs(1));
    }
}

// Dispatch claims this lock before publishing the run. Resume and stop claim it before
// run.lock. Release holds it through worker exit and never takes the record lock.
pub fn lock_lifecycle(store: &Store, id: &RunId) -> Result<Option<fs::File>> {
    if store.load(id)?.launch.target().executor() != Executor::Claude {
        return Ok(None);
    }
    // Cover both the native stop query budget and the process-exit budget.
    let deadline = Instant::now() + Duration::from_secs(22);
    loop {
        if let Some(lock) = try_lock_lifecycle(&store.dir(id))? {
            return Ok(Some(lock));
        }
        ensure!(Instant::now() < deadline, "run {id} busy: timed out waiting for the Claude worker to exit");
        thread::sleep(Duration::from_millis(50));
    }
}

pub fn try_lock_lifecycle(dir: &Path) -> Result<Option<fs::File>> {
    let path = dir.join("claude-worker.lock");
    let lock = fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path)?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error).with_context(|| format!("lock {}", path.display())),
    }
}

fn wait_for_exit(id: &str, pid: u32) -> Result<()> {
    // Claude can clear the listing before its old process exits and can still fork at this point.
    let deadline = Instant::now() + Duration::from_secs(10);
    let pid_arg = pid.to_string();
    loop {
        let (code, text) = output(Command::new("ps").args(["-p", &pid_arg, "-o", "pid="]))?;
        if code == Some(1) && text.is_empty() {
            return Ok(());
        }
        ensure!(code == Some(0), "could not check Claude session {id} process {pid}: {text}");
        ensure!(Instant::now() < deadline, "Claude session {id} is still running after stop (pid {pid})");
        thread::sleep(Duration::from_millis(100));
    }
}

// Find the accepted or recorded agent; once the full identity is recorded, every lookup must match it.
fn identity(
    run: &Run,
    previous: Option<&ClaudeNative>,
    profile: Option<&Path>,
    deadline: Option<Instant>,
) -> Result<(ClaudeNative, Agent)> {
    let recorded = match (previous, &run.launch) {
        (Some(native), _)
        | (
            None,
            Launch::Launched { native: Native::Claude(native), .. }
            | Launch::PendingResume { previous: Native::Claude(native), .. },
        ) => Some(native),
        _ => None,
    };
    let (id, profile, session) = match (recorded, &run.launch) {
        (Some(ClaudeNative { id, session_id, profile }), _) => (id, profile, Some(session_id)),
        (_, Launch::Accepted { id, profile, .. }) => (id, profile, None),
        _ => {
            process::query(job_control(profile).args(["agents", "--json", "--all"]), deadline)?;
            bail!(UnknownError(
                UnknownCause::IdentityMismatch,
                "no recorded Claude identity; inspect launch facts before attaching".into()
            ));
        }
    };
    let a = agents(profile.as_deref(), deadline)?.into_iter().find(|a| &a.id == id).ok_or_else(|| {
        UnknownError(UnknownCause::IdentityMismatch, format!("recorded Claude id {id} absent from agents"))
    })?;
    ensure!(
        !a.session_id.is_empty() && Path::new(&a.cwd) == run.repo && session.is_none_or(|s| s == &a.session_id),
        UnknownError(
            UnknownCause::IdentityMismatch,
            format!(
                "Claude identity mismatch: recorded={id}/{session:?}/{} observed={}/{}/{}",
                run.repo.display(),
                a.id,
                a.session_id,
                a.cwd
            )
        )
    );
    let native = ClaudeNative { id: id.clone(), session_id: a.session_id.clone(), profile: profile.clone() };
    Ok((native, a))
}
pub fn query(run: &Run, profile: Option<&Path>, deadline: Option<Instant>) -> Result<(Observation, ClaudeNative)> {
    let (native, a) = identity(run, None, profile, deadline)?;
    let evidence = format!(
        "id={} session={} status={} state={}",
        a.id,
        a.session_id,
        a.status.as_ref().map_or("none", WorkerStatus::as_str),
        a.state.as_str()
    );
    let Some(state) = a.observed_state() else {
        return Ok((Observation::unknown(UnknownCause::UnrecognizedStatus, evidence), native));
    };
    Ok((Observation::known(state, evidence), native))
}
