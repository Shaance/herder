use crate::{
    domain::{
        Executor, Intent, Launch, LaunchPhase, Native, Observation, ProcessIdentity, Run, ScriptNative, State, Target,
        UnknownCause, UnknownError,
    },
    process::{Script, ScriptSource, on_path, output, query, script_from},
    store::LockedRun,
};
use anyhow::{Context, Result, ensure};
use std::{
    fs,
    io::{self, BufRead, BufReader, ErrorKind},
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

const PID_FILE: &str = "run.pid";
const STOP_BOOKKEEPING_TIMEOUT: Duration = Duration::from_secs(1);

pub fn require_status_tools(source: ScriptSource) -> Result<()> {
    ensure!(
        source.override_dir().is_some() || on_path("jq"),
        "embedded status requires jq on PATH. Install jq or add its executable to PATH."
    );
    Ok(())
}

/// The per-executor differences the script adapters encode: which identity file and receipt key
/// carry the native id, how a launch separates extra arguments, whether status takes the attempt
/// number, and which native identity a receipt names.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ScriptKind {
    Vibe,
    Codex,
    Agy,
}
impl ScriptKind {
    const fn identity_file(self) -> &'static str {
        match self {
            Self::Vibe => "session-id",
            Self::Codex => "thread-id",
            Self::Agy => "conversation-id",
        }
    }
    const fn receipt_key(self) -> &'static str {
        match self {
            Self::Vibe => "SESSION_ID",
            Self::Codex => "THREAD_ID",
            Self::Agy => "CONVERSATION_ID",
        }
    }
    const fn launch_separator(self) -> Option<&'static str> {
        match self {
            Self::Vibe => Some("--"),
            Self::Codex | Self::Agy => None,
        }
    }
    const fn numbered_status(self) -> bool {
        matches!(self, Self::Vibe)
    }
    fn native(self, id: String, pid: NonZeroU32) -> ScriptNative {
        match self {
            Self::Vibe => ScriptNative::Vibe { session_id: id, pid },
            Self::Codex => ScriptNative::Codex { thread_id: id, pid },
            Self::Agy => ScriptNative::Agy { conversation_id: id, pid },
        }
    }
}

pub struct ScriptExecutor {
    pub launch_script: Script,
    pub status_script: Script,
    pub resume_script: Option<Script>,
    kind: ScriptKind,
}
impl ScriptExecutor {
    pub const VIBE: Self = Self {
        launch_script: Script::LaunchVibe,
        status_script: Script::StatusVibe,
        resume_script: Some(Script::ResumeVibe),
        kind: ScriptKind::Vibe,
    };
    pub const CODEX: Self = Self {
        launch_script: Script::LaunchClassic,
        status_script: Script::StatusClassic,
        resume_script: Some(Script::ResumeClassic),
        kind: ScriptKind::Codex,
    };
    pub const AGY: Self = Self {
        launch_script: Script::LaunchAgy,
        status_script: Script::StatusAgy,
        resume_script: None,
        kind: ScriptKind::Agy,
    };
    pub fn for_executor(executor: Executor) -> Option<Self> {
        match executor {
            Executor::Claude => None,
            Executor::Vibe => Some(Self::VIBE),
            Executor::Codex => Some(Self::CODEX),
            Executor::Agy => Some(Self::AGY),
        }
    }
    pub fn for_script(native: &ScriptNative) -> Self {
        match native {
            ScriptNative::Vibe { .. } => Self::VIBE,
            ScriptNative::Codex { .. } => Self::CODEX,
            ScriptNative::Agy { .. } => Self::AGY,
        }
    }
    pub fn status_args(&self, run: &Run) -> Option<String> {
        self.kind.numbered_status().then(|| crate::domain::attempt_suffix(run.launch_attempt()))
    }
    fn native(&self, pid: NonZeroU32, id: String) -> Result<ScriptNative> {
        ensure!(!id.is_empty() && !id.chars().any(char::is_whitespace), "invalid native id");
        Ok(self.kind.native(id, pid))
    }
    fn read_identity(&self, dir: &Path) -> Result<ScriptNative> {
        self.native(
            fs::read_to_string(dir.join(PID_FILE))?.trim().parse()?,
            fs::read_to_string(dir.join(self.kind.identity_file()))?.trim().into(),
        )
    }
    pub fn launch(
        &self,
        run: &Run,
        dir: &Path,
        phase: LaunchPhase<'_, ScriptNative>,
        source: ScriptSource,
    ) -> Result<Option<ScriptNative>> {
        let (mut cmd, suffix, previous) = match phase {
            LaunchPhase::Initial => {
                let mut cmd = script_from(self.launch_script, source);
                cmd.arg(&run.repo).arg(&run.brief).arg(dir).args(self.kind.launch_separator());
                (cmd, run.suffix(), None)
            }
            LaunchPhase::Resume { previous, delta } => {
                let suffix = run.launch_attempt().to_string();
                let mut cmd = script_from(self.resume_script.context("executor has no resume script")?, source);
                cmd.arg(dir).arg(&run.repo).arg(delta).arg(&suffix).arg("--");
                (cmd, suffix, Some(previous))
            }
        };
        cmd.env("PYTHONDONTWRITEBYTECODE", "1")
            .env_remove("REX_SESSION")
            .env_remove("REX_BLOCK")
            .env_remove("REX_SERVER");
        // Vibe 3.2.9 exits 1 on --resume with --model ("--model only applies to a new session"),
        // like the --thinking gate below; other executors still take --model on resume.
        if let Some(model) = &run.model
            && !(matches!(run.launch.target(), Target::Vibe) && previous.is_some())
        {
            cmd.arg("--model").arg(model);
        }
        let effective_extra = run.effective_extra();
        match (run.launch.target(), run.effective_effort(), previous.is_none()) {
            (Target::Codex, Some(effort), _) => {
                cmd.arg("-c").arg(format!("model_reasoning_effort={effort}"));
            }
            (Target::Vibe, Some(effort), true) => {
                cmd.arg("--thinking").arg(effort);
            }
            _ => {}
        }
        if matches!(run.launch.target(), Target::Vibe)
            && let Some(secs) = run.effective_time_limit()
            && !effective_extra.iter().any(|arg| arg == "--time-limit" || arg.starts_with("--time-limit="))
        {
            cmd.arg("--time-limit").arg(secs.to_string());
        }
        cmd.args(effective_extra);
        let (code, text) = output(&mut cmd)?;
        crate::store::atomic(&dir.join(format!("launch{suffix}.log")), text.as_bytes())?;
        if code == Some(3) {
            return Ok(None);
        }
        ensure!(code == Some(0), "{text}");
        if matches!(previous, Some(ScriptNative::Codex { .. })) {
            return Ok(None);
        }
        let native = self.native(field(&text, "PID")?.parse()?, field(&text, self.kind.receipt_key())?.into())?;
        if let Some(old) = previous {
            let ((old_pid, old_id), (pid, id)) = (old.process(), native.process());
            ensure!(old_id == id, "resumed identity disagrees with record: {text}");
            ensure!(old_pid != pid, "resume returned the old pid: {text}");
        }
        Ok(Some(native))
    }
    pub fn query(
        &self,
        run: &Run,
        dir: &Path,
        recorded: Option<&ScriptNative>,
        deadline: Option<Instant>,
        source: ScriptSource,
    ) -> Result<(Observation, Result<ScriptNative>)> {
        let override_script = source.resolve_override(self.status_script);
        ensure!(
            override_script.is_some() || on_path("jq"),
            "embedded status requires jq on PATH. Install jq or add its executable to PATH."
        );
        let status_dir = if matches!(source, ScriptSource::Configured) || override_script.is_some() {
            dir.to_path_buf()
        } else {
            self.status_dir(run, dir)?
        };
        let mut command = script_from(self.status_script, source);
        if matches!(source, ScriptSource::Passive) {
            command.env("HERDER_STATUS_READ_ONLY", "1");
        } else {
            command.env_remove("HERDER_STATUS_READ_ONLY");
        }
        let (stdout, stderr) = query(command.arg(status_dir).args(self.status_args(run)), deadline)?;
        let text = stdout + &stderr;
        let identity = recorded.cloned().map_or_else(|| self.read_identity(dir), Ok);
        if let Ok(native) = &identity {
            confirm(native, dir)?;
            ensure!(
                field(&text, "pid")? == native.process().0.to_string(),
                UnknownError(UnknownCause::IdentityMismatch, format!("status pid disagrees with record: {text}"))
            );
        }
        // Status scripts can print worker stderr after reporting a terminal verdict.
        let verdict =
            text.lines().find_map(|line| line.strip_prefix("verdict: ").and_then(|v| v.split_whitespace().next()));
        let state = match (field(&text, "state")?, verdict) {
            ("alive", _) => State::Running,
            ("unknown", _) if matches!(source, ScriptSource::Passive) => {
                return Ok((Observation::unknown(UnknownCause::QueryFailed, text), identity));
            }
            ("exited", Some("COMPLETED")) => State::Finished,
            ("exited", Some("STOPPED")) => State::Stopped,
            // DIED is a missing executor result, which is expected after TERM.
            ("exited", Some("DIED"))
                if matches!(run.launch, Launch::Launched { intent: Intent::StopSent { worker: Some(_), .. }, .. }) =>
            {
                State::Stopped
            }
            ("exited", Some("DIED" | "FAILED")) => State::Failed,
            _ => return Ok((Observation::unknown(UnknownCause::UnrecognizedStatus, text), identity)),
        };
        Ok((Observation::known(state, text), identity))
    }

    pub fn status_dir(&self, run: &Run, dir: &Path) -> Result<PathBuf> {
        // The status adapters match the literal path in the active worker's argv.
        let attempt = run.launch_attempt();
        let recorded = if attempt == NonZeroU32::MIN {
            run.brief.parent().map(Path::to_path_buf)
        } else if let Some(path) = &run.resume_worker_dir {
            Some(path.clone())
        } else {
            self.legacy_resume_dir(dir, attempt)?
        };
        if let Some(recorded) = recorded
            && (recorded.as_os_str() == dir.as_os_str()
                || (recorded.is_absolute() && recorded.canonicalize().is_ok_and(|path| path == dir)))
        {
            return Ok(recorded);
        }
        let pid: NonZeroU32 = fs::read_to_string(dir.join(PID_FILE))?.trim().parse()?;
        let pid = libc::pid_t::try_from(pid.get())?;
        // SAFETY: this is a positive process ID and signal zero only checks existence.
        let absent =
            unsafe { libc::kill(pid, 0) } == -1 && io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
        ensure!(
            absent,
            UnknownError(
                UnknownCause::IdentityMismatch,
                "active worker path is missing or no longer resolves to this run".into()
            )
        );
        // A vanished process no longer needs an argv match to read settlement evidence.
        Ok(dir.into())
    }

    fn legacy_resume_dir(&self, dir: &Path, attempt: NonZeroU32) -> Result<Option<PathBuf>> {
        let log = match fs::read_to_string(dir.join(format!("launch{attempt}.log"))) {
            Ok(log) => log,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        // Older accepted attempts carry the adapter's successful receipt.
        let Some(native) = self.read_identity(dir).ok() else { return Ok(None) };
        let (pid, native_id) = native.process();
        let key = self.kind.receipt_key();
        let ending = format!(" PID={pid} {key}={native_id} SUFFIX={attempt}");
        Ok(log.lines().next().and_then(|line| line.strip_prefix("RUN_DIR=")?.strip_suffix(&ending)).map(PathBuf::from))
    }
}
/// Whether a resumed scripted worker has named its identity yet. Codex reports it in
/// `thread.started`, Vibe in the stream's opening `sessionId`; until that record lands the attempt
/// stays pending instead of confirming an unproven identity. Agy has no resume evidence to wait for.
pub fn resume_identity_recorded(previous: &ScriptNative) -> bool {
    match previous {
        ScriptNative::Codex { .. } | ScriptNative::Vibe { .. } => true,
        ScriptNative::Agy { .. } => false,
    }
}

/// Whether a resumed worker names its session only in a record written after the launch gate.
/// Such a resume stays pending until that record lands, and an error reading it must reach the
/// caller instead of reading as "no identity yet".
pub fn resume_identity_landed(run: &Run, dir: &Path, previous: &ScriptNative, pid: NonZeroU32) -> Result<bool> {
    match previous {
        ScriptNative::Codex { thread_id, .. } => codex_resume_started(run, dir, thread_id, pid),
        ScriptNative::Vibe { session_id, .. } => check_vibe_resume_session(run, dir, session_id, pid),
        ScriptNative::Agy { .. } => Ok(true),
    }
}

fn codex_resume_started(run: &Run, dir: &Path, thread_id: &str, pid: NonZeroU32) -> Result<bool> {
    let path = dir.join(run.launch_events_name());
    let Some(event) = codex_thread_started(&path).with_context(|| format!("read {}", path.display()))? else {
        return Ok(false);
    };
    let observed = event["thread_id"].as_str();
    ensure!(
        observed == Some(thread_id),
        UnknownError(
            UnknownCause::IdentityMismatch,
            format!(
                "Codex resume pid {pid}: expected thread {thread_id:?}, observed {:?}",
                observed.unwrap_or("<missing or invalid>")
            )
        )
    );
    Ok(true)
}

/// Whether the resumed Vibe worker has named its session yet. Vibe writes the session id in the
/// stream's opening record, so an absent or incomplete first record is `Ok(false)` (the attempt is
/// still pending confirmation); a first record that disagrees with the resume it was given, or
/// cannot name a session at all, fails closed.
fn check_vibe_resume_session(run: &Run, dir: &Path, session_id: &str, pid: NonZeroU32) -> Result<bool> {
    let path = dir.join(run.launch_events_name());
    let stream = match fs::File::open(&path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error).with_context(|| format!("open {}", path.display())),
    };
    let mut line = Vec::new();
    BufReader::new(stream).read_until(b'\n', &mut line).with_context(|| format!("read {}", path.display()))?;
    if !line.ends_with(b"\n") {
        return Ok(false);
    }
    let mismatch = |detail: String| UnknownError(UnknownCause::IdentityMismatch, detail);
    let event: serde_json::Value = serde_json::from_slice(&line)
        .map_err(|error| mismatch(format!("Vibe resume pid {pid}: unreadable opening event: {error}")))?;
    let observed = event["sessionId"]
        .as_str()
        .ok_or_else(|| mismatch(format!("Vibe resume pid {pid}: opening event names no session")))?;
    ensure!(
        observed == session_id,
        mismatch(format!("Vibe resume pid {pid}: expected session {session_id:?}, observed {observed:?}"))
    );
    Ok(true)
}

fn codex_thread_started(path: &Path) -> std::io::Result<Option<serde_json::Value>> {
    let mut stream = match fs::File::open(path) {
        Ok(file) => BufReader::new(file),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let mut line = Vec::new();
    loop {
        stream.read_until(b'\n', &mut line)?;
        if !line.ends_with(b"\n") {
            return Ok(None);
        }
        if let Ok(event) = serde_json::from_slice::<serde_json::Value>(&line)
            && event["type"] == "thread.started"
        {
            return Ok(Some(event));
        }
        line.clear();
    }
}

fn field<'a>(text: &'a str, key: &str) -> Result<&'a str> {
    text.split_whitespace()
        .find_map(|s| s.strip_prefix(&format!("{key}=")))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("missing {key}: {text}"))
}
pub fn confirm(native: &ScriptNative, dir: &Path) -> Result<()> {
    let (executor, (pid, id)) = (ScriptExecutor::for_script(native), native.process());
    ensure!(
        fs::read_to_string(dir.join(PID_FILE))?.trim() == pid.to_string()
            && fs::read_to_string(dir.join(executor.kind.identity_file()))?.trim() == id,
        UnknownError(UnknownCause::IdentityMismatch, "executor files disagree with recorded identity".into())
    );
    Ok(())
}
fn confirm_stop(
    native: &ScriptNative,
    suffix: &str,
    report_name: &str,
    dir: &Path,
    pid: i32,
) -> Result<Option<ProcessIdentity>> {
    confirm(native, dir)?;
    let (code, args) = output(Command::new("ps").env("LC_ALL", "C").env("TZ", "UTC0").args([
        "-p",
        &pid.to_string(),
        "-o",
        "stat=,lstart=,args=",
    ]))?;
    if code == Some(1) && args.trim().is_empty() {
        return Ok(None);
    }
    ensure!(code == Some(0), "exit {code:?}: {args}");
    let mut fields = args.split_whitespace();
    if fields.next().context("ps did not report worker status")?.starts_with('Z') {
        return Ok(None);
    }
    let marker = match native {
        ScriptNative::Vibe { .. } => dir.join(format!("out{suffix}")),
        ScriptNative::Agy { .. } => dir.join("agy.log"),
        ScriptNative::Codex { .. } => dir.join(report_name),
    };
    ensure!(
        format!("{} ", args.trim()).contains(&format!(" {} ", marker.display())),
        "pid {pid} command does not belong to this run; refusing TERM"
    );
    let lstart = fields.take(5).collect::<Vec<_>>().join(" ");
    Ok(Some(ProcessIdentity { pid, lstart }))
}

struct ProcessRow {
    identity: ProcessIdentity,
    ppid: i32,
    pgid: i32,
}

fn snapshot(deadline: Option<Instant>) -> Result<Vec<ProcessRow>> {
    let ps = crate::process::checked_until(
        Command::new("ps").env("LC_ALL", "C").env("TZ", "UTC0").args(["-Ao", "pid=,ppid=,pgid=,stat=,lstart="]),
        deadline,
    )?;
    Ok(ps
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let (pid, ppid, pgid) =
                (fields.next()?.parse().ok()?, fields.next()?.parse().ok()?, fields.next()?.parse().ok()?);
            let stat = fields.next()?;
            let lstart = fields.collect::<Vec<_>>().join(" ");
            (pid > 1 && !stat.starts_with('Z') && !lstart.is_empty()).then_some(ProcessRow {
                identity: ProcessIdentity { pid, lstart },
                ppid,
                pgid,
            })
        })
        .collect())
}

fn living<'a>(rows: &'a [ProcessRow], recorded: &'a [ProcessIdentity]) -> impl Iterator<Item = &'a ProcessRow> {
    rows.iter().filter(|row| recorded.contains(&row.identity))
}

fn signal(name: &str, pids: &[i32], deadline: Option<Instant>) -> Result<()> {
    if pids.is_empty() {
        return Ok(());
    }
    match crate::process::checked_until(
        Command::new("kill").env("LC_ALL", "C").args([name, "--"]).args(pids.iter().map(i32::to_string)),
        deadline,
    ) {
        Err(error) if error.to_string().lines().all(|line| line.trim_end().ends_with(": No such process")) => Ok(()),
        result => result.map(drop),
    }
}

pub fn stop(run: &mut Run, store: &LockedRun) -> Result<bool> {
    let (suffix, report_name) = (run.suffix(), run.report_name());
    let Launch::Launched { native: Native::Script(native), intent } = &mut run.launch else {
        anyhow::bail!("no recorded identity")
    };
    let (pid, _) = native.process();
    let pid = i32::try_from(pid.get())?;
    let (signal_worker, descendants) = match intent {
        Intent::StopSent { worker: Some(prior), descendants } => {
            let rows = snapshot(None)?;
            let mut worker = rows.iter().find(|row| row.identity.pid == pid).filter(|row| row.identity == *prior);
            if let Some(row) = worker {
                ensure!(row.pgid == pid, "pid {pid} is not its own process group; refusing TERM");
                if let Some(confirmed) = confirm_stop(native, &suffix, &report_name, &store.dir, pid)? {
                    ensure!(row.identity == confirmed, "pid {pid} start time changed; refusing TERM");
                } else {
                    worker = None;
                }
            }
            (worker.is_some(), descendants.clone())
        }
        Intent::Running | Intent::Unconfirmed { .. } | Intent::Stopped | Intent::StopSent { worker: None, .. } => {
            let Some(confirmed) = confirm_stop(native, &suffix, &report_name, &store.dir, pid)? else {
                return Ok(false);
            };
            let rows = snapshot(None)?;
            let Some(worker) = rows.iter().find(|row| row.identity.pid == pid) else { return Ok(false) };
            ensure!(worker.identity == confirmed, "pid {pid} start time changed; refusing TERM");
            ensure!(worker.pgid == pid, "pid {pid} is not its own process group; refusing TERM");
            let mut descendants = Vec::new();
            let mut parents = vec![pid];
            while let Some(parent) = parents.pop() {
                for row in rows.iter().filter(|row| row.ppid == parent) {
                    parents.push(row.identity.pid);
                    descendants.push(row.identity.clone());
                }
            }
            *intent = Intent::StopSent { worker: Some(confirmed), descendants: descendants.clone() };
            store.save(run)?;
            (true, descendants)
        }
    };
    if signal_worker {
        signal("-TERM", &[-pid], None)?;
    }
    if !descendants.is_empty() {
        let rows = snapshot(None)?;
        let groups: std::collections::BTreeSet<_> = living(&rows, &descendants)
            .map(|row| row.pgid)
            .filter(|group| descendants.iter().any(|child| child.pid == *group))
            .collect();
        signal("-TERM", &groups.iter().map(|group| -group).collect::<Vec<_>>(), None)?;
        let individuals: Vec<_> = living(&snapshot(None)?, &descendants)
            .filter(|row| !groups.contains(&row.pgid) && (!signal_worker || row.pgid != pid))
            .map(|row| row.identity.pid)
            .collect();
        signal("-TERM", &individuals, None)?;
    }
    Ok(true)
}

pub enum StopProgress {
    PendingWorker(Observation),
    PendingChildren(Observation),
    Exited,
}

pub fn stop_progress(
    worker: &ProcessIdentity,
    descendants: &[ProcessIdentity],
    deadline: Option<Instant>,
) -> StopProgress {
    let limit = Instant::now() + STOP_BOOKKEEPING_TIMEOUT;
    let rows = match snapshot(Some(deadline.map_or(limit, |deadline| deadline.min(limit)))) {
        Ok(rows) => rows,
        Err(error) => {
            return StopProgress::PendingWorker(Observation::unknown(
                UnknownCause::QueryFailed,
                format!("stop sent; could not check processes: {error:#}"),
            ));
        }
    };
    let worker_evidence = living(&rows, std::slice::from_ref(worker))
        .next()
        .map(|_| format!("stop sent; worker {} still running", worker.pid));
    let children: Vec<_> = living(&rows, descendants).map(|row| row.identity.pid.to_string()).collect();
    if !children.is_empty() {
        let worker_alive = worker_evidence.is_some();
        let label = if children.len() == 1 { "child process" } else { "child processes" };
        let prefix = worker_evidence.map_or_else(|| "stop sent; ".into(), |worker| format!("{worker}; "));
        let observation = Observation::known(
            State::Running,
            format!("{prefix}{} {label} still running: {}", children.len(), children.join(", ")),
        );
        return if worker_alive {
            StopProgress::PendingWorker(observation)
        } else {
            StopProgress::PendingChildren(observation)
        };
    }
    worker_evidence.map_or(StopProgress::Exited, |evidence| {
        StopProgress::PendingWorker(Observation::known(State::Running, evidence))
    })
}

pub fn kill_stop_descendants(run: &Run) -> Result<()> {
    if let Launch::Launched { intent: Intent::StopSent { descendants, .. }, .. } = &run.launch
        && !descendants.is_empty()
    {
        let rows = snapshot(Some(Instant::now() + STOP_BOOKKEEPING_TIMEOUT))?;
        let survivors: Vec<_> = living(&rows, descendants).map(|row| row.identity.pid).collect();
        signal("-KILL", &survivors, Some(Instant::now() + STOP_BOOKKEEPING_TIMEOUT))?;
    }
    Ok(())
}

pub fn hard_kill_stopped(run: &Run) -> Result<()> {
    if let Launch::Launched { intent: Intent::StopSent { worker, descendants }, .. } = &run.launch {
        let rows = snapshot(Some(Instant::now() + STOP_BOOKKEEPING_TIMEOUT))?;
        let mut targets = Vec::new();
        if let Some(worker_id) = worker
            && let Some(row) = living(&rows, std::slice::from_ref(worker_id)).next()
            && row.pgid == worker_id.pid
        {
            targets.push(-worker_id.pid);
        }
        targets.extend(living(&rows, descendants).map(|row| row.identity.pid));
        signal("-KILL", &targets, Some(Instant::now() + STOP_BOOKKEEPING_TIMEOUT))?;
    }
    Ok(())
}
