use anyhow::{Context, Result, ensure};
use std::{
    env,
    io::{Read, Seek},
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::atomic::{AtomicI32, Ordering},
    time::{Duration, Instant},
};

const EXECUTOR_QUERY_TIMEOUT: Duration = Duration::from_secs(10);
pub const OSC7577_TOKEN: &str = "OSC7577_TOKEN";
/// Poll interval of the wait loops that must notice a deadline, a signal or a dead group.
const POLL_INTERVAL: Duration = Duration::from_millis(20);

pub fn output(cmd: &mut Command) -> Result<(Option<i32>, String)> {
    let capture = capture(cmd, None, Termination::Immediate)?;
    Ok((capture.status.and_then(|status| status.code()), capture.combined()))
}
pub fn checked(cmd: &mut Command) -> Result<String> {
    checked_until(cmd, None)
}
pub fn checked_until(cmd: &mut Command, deadline: Option<Instant>) -> Result<String> {
    Ok(String::from_utf8_lossy(&checked_bytes_until(cmd, deadline)?).into_owned())
}
pub fn checked_bytes_until(cmd: &mut Command, deadline: Option<Instant>) -> Result<Vec<u8>> {
    let capture = capture(cmd, deadline, Termination::Immediate)?;
    let status = capture.status.context("command timed out")?;
    ensure!(
        status.success(),
        "exit {:?}: {}{}",
        status.code(),
        String::from_utf8_lossy(&capture.stdout),
        String::from_utf8_lossy(&capture.stderr)
    );
    Ok(capture.stdout)
}

pub fn query(cmd: &mut Command, deadline: Option<Instant>) -> Result<(String, String)> {
    let limit = Instant::now() + EXECUTOR_QUERY_TIMEOUT;
    let capture = capture(cmd, Some(deadline.map_or(limit, |end| end.min(limit))), Termination::Immediate)?;
    let (stdout, stderr) = (capture.stdout(), capture.stderr());
    let status = capture.status.ok_or_else(|| anyhow::anyhow!("executor query timed out: {stdout}{stderr}"))?;
    ensure!(status.success(), "exit {:?}: {stdout}{stderr}", status.code());
    Ok((stdout, stderr))
}

pub fn bounded_output(cmd: &mut Command, deadline: Instant) -> Result<(Option<ExitStatus>, String, String)> {
    let capture = capture(cmd, Some(deadline), Termination::Immediate)?;
    Ok((capture.status, capture.stdout(), capture.stderr()))
}

/// How a spawned command's process group is terminated when a deadline passes or Herder is
/// cancelled, and whether the group is still Herder's after the leader exits.
#[derive(Clone, Copy)]
enum Termination {
    /// SIGKILL the group the moment the deadline passes. Nothing is signalled after a normal
    /// exit: a launcher (`claude --bg`, the launch scripts) leaves a deliberately detached
    /// worker behind, and Herder's own cancellation must not reach it either.
    Immediate,
    /// Catch SIGTERM/SIGINT while the command runs, SIGTERM the whole group at the deadline or
    /// on cancellation with SIGKILL after `grace`, and terminate members the group still holds
    /// on a normal exit: a verification command owns its whole group.
    Grace(Duration),
}

impl Termination {
    /// SIGTERM-to-SIGKILL grace; `None` kills the group without a term window.
    fn grace(self) -> Option<Duration> {
        match self {
            Self::Immediate => None,
            Self::Grace(grace) => Some(grace),
        }
    }
}

/// What one spawned command produced: its exit status (`None` when ended by the deadline or a
/// cancellation) and the bytes its unlinked stdout/stderr capture files hold.
struct Capture {
    status: Option<ExitStatus>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl Capture {
    fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }

    fn stderr(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }

    /// stdout followed by stderr, the order a caller reading a command's message wants.
    fn combined(&self) -> String {
        format!("{}{}", self.stdout(), self.stderr())
    }
}

fn read_capture(file: &mut std::fs::File) -> Result<Vec<u8>> {
    let size = file.metadata()?.len();
    file.rewind()?;
    let mut bytes = Vec::new();
    file.take(size).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Open an unlinked scratch file for bounded/graceful child stdio in `/tmp` so a checkout-local
/// `TMPDIR` never receives temporary files (matching `dispatch_brief_skips_*_tmpdir`).
fn scratch_file() -> std::io::Result<std::fs::File> {
    tempfile::tempfile_in("/tmp").or_else(|_| tempfile::tempfile())
}

/// The one owner of "spawn a command captured, bound it by a deadline, and kill its group":
/// unbounded foreground commands (`deadline.is_none() && grace.is_none()`) run directly in
/// Herder's own process group over pipes so foreground cancellation reaches the child and no
/// temporary files are created. Bounded or graceful commands route stdio to unlinked scratch
/// files in `/tmp` in their own process group so grandchildren can never hang the reader and
/// deadlines/cancellation kill the whole group.
fn capture(cmd: &mut Command, deadline: Option<Instant>, termination: Termination) -> Result<Capture> {
    let grace = termination.grace();
    if deadline.is_none() && grace.is_none() {
        let out = cmd
            .env_remove(OSC7577_TOKEN)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("execute {:?}", cmd.get_program()))?;
        return Ok(Capture { status: Some(out.status), stdout: out.stdout, stderr: out.stderr });
    }
    if grace.is_some()
        && let Some(signum) = received_signal()
    {
        reraise(signum);
    }
    if let Some(deadline) = deadline {
        ensure!(Instant::now() < deadline, "command deadline elapsed");
    }
    let _signals = grace.map(|_| SignalGuard::install());
    let mut stdout = scratch_file()?;
    let mut stderr = scratch_file()?;
    let mut child = cmd
        .env_remove(OSC7577_TOKEN)
        .stdin(Stdio::null())
        .stdout(stdout.try_clone()?)
        .stderr(stderr.try_clone()?)
        .process_group(0)
        .spawn()
        .with_context(|| format!("execute {:?}", cmd.get_program()))?;
    let pgid = libc::pid_t::try_from(child.id()).unwrap_or(0);
    let kill_grace = grace.unwrap_or_default();
    // The engine's one way to end the group at the deadline: SIGKILL straight away for
    // `Immediate`, SIGTERM then SIGKILL after the grace for a group Herder owns.
    let stop = |child: &mut std::process::Child| match grace {
        Some(_) => terminate_process_group(child, pgid, kill_grace),
        None => kill_group_now(child, pgid),
    };
    let status = loop {
        if grace.is_some()
            && let Some(signum) = received_signal()
        {
            terminate_process_group(&mut child, pgid, kill_grace.min(VERIFY_CANCEL_GRACE))?;
            reraise(signum);
        }
        // The deadline is checked before collecting an exit status, so a command that finishes
        // after it is never accepted as completed.
        if deadline.is_some_and(|end| Instant::now() >= end) {
            stop(&mut child)?;
            break None;
        }
        if let Some(status) = child.try_wait()? {
            // Re-check after collecting status in case Herder was descheduled across the deadline.
            if deadline.is_some_and(|end| Instant::now() >= end) {
                if group_alive(pgid) {
                    stop(&mut child)?;
                }
                break None;
            }
            break Some(status);
        }
        let pause =
            deadline.map_or(POLL_INTERVAL, |end| POLL_INTERVAL.min(end.saturating_duration_since(Instant::now())));
        std::thread::sleep(pause);
    };
    if status.is_some() && grace.is_some() && group_alive(pgid) {
        // The leader exited but left background descendants behind in its group.
        terminate_process_group(&mut child, pgid, kill_grace)?;
    }
    let stdout = read_capture(&mut stdout)?;
    let stderr = read_capture(&mut stderr)?;
    if grace.is_some()
        && let Some(signum) = received_signal()
    {
        reraise(signum);
    }
    Ok(Capture { status, stdout, stderr })
}

/// Grace period between SIGTERM and SIGKILL when terminating a verification command's process group.
const VERIFY_COMMAND_GRACE: Duration = Duration::from_secs(2);
/// Shorter grace used when Herder itself receives SIGTERM/SIGINT, leaving margin inside an outer
/// supervisor's own 2s SIGTERM->SIGKILL grace (such as Drover's) so resistant check groups are
/// SIGKILL'd before Herder is killed.
const VERIFY_CANCEL_GRACE: Duration = Duration::from_millis(500);

static RECEIVED_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn note_signal(signum: libc::c_int) {
    RECEIVED_SIGNAL.store(signum, Ordering::SeqCst);
}

fn received_signal() -> Option<libc::c_int> {
    match RECEIVED_SIGNAL.load(Ordering::SeqCst) {
        0 => None,
        signum => Some(signum),
    }
}

/// Catches SIGTERM and SIGINT while a verification command runs, recording the signal instead of
/// killing Herder at once, so the command's own process group is terminated before Herder exits.
/// Restores the previous handlers on drop.
struct SignalGuard {
    previous: [(libc::c_int, libc::sigaction); 2],
}

impl SignalGuard {
    fn install() -> Self {
        // SAFETY: a zeroed sigaction is valid; the handler and mask are set field by field below.
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = note_signal as *const () as usize;
        // SAFETY: `action.sa_mask` is a valid, zeroed signal set.
        unsafe { libc::sigemptyset(&mut action.sa_mask) };
        // SAFETY: a zeroed sigaction is a valid slot for the previous handler.
        let mut previous: [(libc::c_int, libc::sigaction); 2] = [(0, unsafe { std::mem::zeroed() }); 2];
        for (slot, signum) in previous.iter_mut().zip([libc::SIGTERM, libc::SIGINT]) {
            slot.0 = signum;
            // SAFETY: `action` is a valid plain handler (no SA_SIGINFO) and `slot.1` receives the
            // previous action for that signal.
            unsafe { libc::sigaction(signum, &action, &mut slot.1) };
        }
        Self { previous }
    }
}

impl Drop for SignalGuard {
    fn drop(&mut self) {
        for (signum, action) in &self.previous {
            // SAFETY: restores the handler that was active before `install`.
            unsafe { libc::sigaction(*signum, action, std::ptr::null_mut()) };
        }
    }
}

/// Exits by the signal Herder received, after the check's process group has been terminated, so
/// the exit status matches an unhandled signal.
fn reraise(signum: libc::c_int) -> ! {
    // SAFETY: restores the default action and re-raises; `abort` is unreachable unless the
    // signal is blocked.
    unsafe {
        libc::signal(signum, libc::SIG_DFL);
        libc::raise(signum);
    }
    std::process::abort()
}

/// Runs a verification command in its own process group with unlinked stdio captures, so a
/// grandchild holding the command's stdout or stderr can never hang the reader. At `deadline`
/// the whole group receives SIGTERM, then SIGKILL after a grace period; a group that outlives
/// its leader on normal exit is terminated the same way. Returns the exit status (`None` on
/// timeout) and the combined stdout + stderr captured so far.
pub fn run_verify_command(cmd: &mut Command, deadline: Option<Instant>) -> Result<(Option<ExitStatus>, String)> {
    run_verify_command_with_grace(cmd, deadline, VERIFY_COMMAND_GRACE)
}

fn run_verify_command_with_grace(
    cmd: &mut Command,
    deadline: Option<Instant>,
    grace: Duration,
) -> Result<(Option<ExitStatus>, String)> {
    let capture = capture(cmd, deadline, Termination::Grace(grace))?;
    Ok((capture.status, capture.combined()))
}

fn group_alive(pgid: libc::pid_t) -> bool {
    if pgid <= 0 {
        return false;
    }
    // SAFETY: signal zero only checks whether the process group exists.
    let result = unsafe { libc::kill(-pgid, 0) };
    result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// SIGKILLs the group and reaps the direct child, with no term window: the deadline already
/// passed for a command Herder does not own (a launch script, a launcher whose worker detached).
fn kill_group_now(child: &mut std::process::Child, pgid: libc::pid_t) -> Result<()> {
    if pgid > 0 {
        // SAFETY: the group id is the spawned child's own positive pid; SIGKILL cannot be caught.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
    }
    let _ = child.kill();
    child.wait()?;
    Ok(())
}

/// Signals a whole process group: SIGTERM, up to `grace` for every member to exit, then SIGKILL.
/// External cancellation arriving mid-grace shortens the remaining wait to `VERIFY_CANCEL_GRACE`
/// so Herder escalates before an outer supervisor's own grace expires. Reaps the direct child
/// either way and briefly waits for killed grandchildren to disappear.
fn terminate_process_group(child: &mut std::process::Child, pgid: libc::pid_t, grace: Duration) -> Result<()> {
    if pgid <= 0 {
        return Ok(());
    }
    // SAFETY: the group id is the spawned child's own positive pid.
    unsafe { libc::kill(-pgid, libc::SIGTERM) };
    let mut deadline = Instant::now() + grace;
    let mut shortened = false;
    let mut alive = true;
    loop {
        let _ = child.try_wait()?;
        if !group_alive(pgid) {
            alive = false;
            break;
        }
        if !shortened && received_signal().is_some() {
            deadline = deadline.min(Instant::now() + VERIFY_CANCEL_GRACE);
            shortened = true;
        }
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())));
    }
    if alive {
        // SAFETY: same group id; SIGKILL cannot be caught or ignored.
        unsafe { libc::kill(-pgid, libc::SIGKILL) };
        let _ = child.kill();
    }
    let _ = child.wait();
    if alive {
        // Init can lag reaping killed grandchildren; give the group a moment to disappear.
        let reap_wait = if shortened { Duration::from_millis(200) } else { Duration::from_millis(500) };
        let reap_deadline = Instant::now() + reap_wait;
        while group_alive(pgid) && Instant::now() < reap_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    Ok(())
}
pub fn home() -> PathBuf {
    env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."))
}
#[derive(Clone, Copy)]
pub enum Script {
    CheckBrief,
    CollectEvidence,
    LaunchVibe,
    StatusVibe,
    ResumeVibe,
    LaunchClassic,
    StatusClassic,
    ResumeClassic,
    LaunchAgy,
    StatusAgy,
}

#[derive(Clone, Copy)]
pub enum ScriptSource {
    Configured,
    Embedded,
    Passive,
}

impl ScriptSource {
    pub fn override_dir(self) -> Option<PathBuf> {
        match self {
            Self::Configured => env::var_os("HERDER_SKILLS_DIR").map(PathBuf::from),
            Self::Embedded => None,
            Self::Passive => env::var_os("HERDER_SKILLS_DIR")
                .map(PathBuf::from)
                .filter(|path| path.join(".herder-passive-status-v1").is_file()),
        }
    }

    pub fn resolve_override(self, script: Script) -> Option<PathBuf> {
        let dir = self.override_dir()?;
        let candidate = dir.join(script.relative_path());
        if script.has_embedded_fallback()
            && std::fs::symlink_metadata(&candidate).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return None;
        }
        Some(candidate)
    }
}

pub fn script(script: Script) -> Command {
    script_from(script, ScriptSource::Configured)
}

impl Script {
    /// Path of the script under the skills directory.
    pub fn relative_path(self) -> &'static str {
        self.source().0
    }
    /// Whether this script originates in Herder and falls back to its embedded copy when omitted from HERDER_SKILLS_DIR.
    pub fn has_embedded_fallback(self) -> bool {
        matches!(self, Self::LaunchAgy | Self::StatusAgy)
    }
    /// The relative path, the file name and the embedded text.
    fn source(self) -> (&'static str, &'static str, &'static str) {
        macro_rules! embedded {
            ($owner:literal, $file:literal) => {
                (
                    concat!($owner, "/scripts/", $file),
                    $file,
                    include_str!(concat!("../vendor/ai-skills/", $owner, "/scripts/", $file)),
                )
            };
        }
        match self {
            Script::CheckBrief => embedded!("implementer-core", "check_brief.sh"),
            Script::CollectEvidence => embedded!("implementer-core", "collect_evidence.sh"),
            Script::LaunchVibe => embedded!("vibe-implementer", "launch_vibe.sh"),
            Script::StatusVibe => embedded!("vibe-implementer", "status_vibe.sh"),
            Script::ResumeVibe => embedded!("vibe-implementer", "resume_vibe.sh"),
            Script::LaunchClassic => embedded!("codex-implementer", "launch_classic.sh"),
            Script::StatusClassic => embedded!("codex-implementer", "status_classic.sh"),
            Script::ResumeClassic => embedded!("codex-implementer", "resume_classic.sh"),
            Script::LaunchAgy => embedded!("agy-review", "launch_agy.sh"),
            Script::StatusAgy => embedded!("agy-review", "status_agy.sh"),
        }
    }
}

pub fn script_from(script: Script, source: ScriptSource) -> Command {
    if let Some(path) = source.resolve_override(script) {
        return Command::new(path);
    }
    let (_, file, text) = script.source();
    let mut cmd = Command::new("bash");
    cmd.args(["-c", text, file]);
    cmd
}
pub fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    path.metadata().is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}
pub fn on_path(name: &str) -> bool {
    env::split_paths(&env::var_os("PATH").unwrap_or_default()).any(|p| executable(&p.join(name)))
}
pub fn profile(value: Option<PathBuf>) -> Result<Option<PathBuf>> {
    value
        .or_else(|| env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from))
        .map(|p| std::path::absolute(p).map_err(Into::into))
        .transpose()
}
pub fn lint(brief: &Path, mode: &str) -> Result<()> {
    checked(script(Script::CheckBrief).arg(brief).arg(mode))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_returns_when_descendant_inherits_output() {
        let started = Instant::now();
        let result = query(Command::new("/bin/sh").args(["-c", "sleep 6 & printf stdout; printf stderr >&2"]), None);
        let (stdout, stderr) = result.unwrap();
        assert_eq!(stdout, "stdout");
        assert_eq!(stderr, "stderr");
        assert!(started.elapsed() < Duration::from_secs(4), "query waited for its descendant");
    }

    fn pid_exists(pid: libc::pid_t) -> bool {
        // SAFETY: signal zero only checks whether the process exists.
        (unsafe { libc::kill(pid, 0) }) == 0
    }

    fn wait_for_death(pid: libc::pid_t) -> bool {
        (0..100).any(|_| {
            if !pid_exists(pid) {
                return true;
            }
            std::thread::sleep(Duration::from_millis(50));
            false
        })
    }

    #[test]
    fn verify_command_timeout_kills_term_ignoring_grandchild_after_grace() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        // The grandchild ignores SIGTERM, so only the post-grace SIGKILL removes it.
        let script = format!("(trap '' TERM; exec sleep 30) & echo $! > '{}'; wait", pid_file.display());
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &script]);
        let started = Instant::now();
        let (status, _) = run_verify_command_with_grace(
            &mut cmd,
            Some(Instant::now() + Duration::from_millis(300)),
            Duration::from_millis(100),
        )
        .unwrap();
        assert!(status.is_none(), "the hanging command reported an exit status");
        assert!(started.elapsed() < Duration::from_secs(3), "took {:?}", started.elapsed());
        let pid: libc::pid_t = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        assert!(wait_for_death(pid), "grandchild {pid} survived the timeout");
    }

    #[test]
    fn verify_command_normal_exit_reaps_background_grandchild() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("grandchild.pid");
        let script = format!("sleep 30 & echo $! > '{}'", pid_file.display());
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", &script]);
        let started = Instant::now();
        let (status, _) = run_verify_command_with_grace(&mut cmd, None, Duration::from_millis(100)).unwrap();
        assert_eq!(status.map(|status| status.code()), Some(Some(0)));
        assert!(started.elapsed() < Duration::from_secs(3), "waited for the grandchild");
        let pid: libc::pid_t = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        assert!(wait_for_death(pid), "grandchild {pid} outlived its leader");
    }

    #[test]
    fn verify_command_finishing_after_the_deadline_is_never_accepted() {
        // Each command exits two milliseconds after its deadline. The poll loop must check the
        // deadline before collecting an exit status, so every run reports a timeout; accepting any
        // of them means the deadline was checked after try_wait. Deadlines step by 1ms so the 20ms
        // poll phase sweeps every alignment and cannot systematically miss the late exit.
        for step in 1..20u64 {
            let budget_ms = 100 + step;
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", &format!("sleep 0.{:03}", budget_ms + 2)]);
            let (status, _) = run_verify_command_with_grace(
                &mut cmd,
                Some(Instant::now() + Duration::from_millis(budget_ms)),
                Duration::from_millis(50),
            )
            .unwrap();
            assert!(status.is_none(), "step {step}: a command that finished after the deadline was accepted");
        }
    }
}
