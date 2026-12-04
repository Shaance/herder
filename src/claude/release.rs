use super::{agents, command, try_lock_lifecycle};
use crate::{
    domain::{Intent, Launch, Native, Run},
    process::{self, OSC7577_TOKEN},
    store::{self, RunId, Store},
};
use anyhow::Result;
#[cfg(any(target_os = "macos", test))]
use anyhow::{bail, ensure};
use serde::Deserialize;
use std::{
    fs, io,
    num::NonZeroU32,
    os::unix::{fs::MetadataExt, process::CommandExt},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

pub(crate) mod receipt;

// Job control is profile-wide. The recorded checkout can be gone while a worker still lives.
const JOB_CONTROL_DIR: &str = "/";

pub fn after_hook(dir: &Path, attempt: NonZeroU32, inode: u64, session: &str) -> Result<()> {
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("claude-release")
        .arg(dir)
        .arg(attempt.to_string())
        .arg(inode.to_string())
        .arg(session)
        .arg(std::process::id().to_string())
        .env_remove(OSC7577_TOKEN)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Detach from Claude's process group and hook I/O before the hook returns.
    unsafe {
        cmd.pre_exec(|| if libc::setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
    cmd.spawn()?;
    Ok(())
}

pub fn after_report(dir: &Path, attempt: NonZeroU32, inode: u64, session: &str, hook_pid: u32) -> Result<()> {
    let (store, id) = Store::from_run_dir(&dir.canonicalize()?)?;
    let deadline = Instant::now() + Duration::from_secs(45);
    let mut next_query = Instant::now();
    let mut retry = Duration::from_secs(1);
    while Instant::now() < deadline {
        // The finalizer must never wait on the run from inside the Stop hook.
        if unsafe { libc::getppid() } as u32 != hook_pid {
            let run = store.load(&id)?;
            if run.launch_attempt() != attempt
                || store::nonempty_report_metadata(&dir.join(run.launch_report_name()))
                    .is_none_or(|report| report.ino() != inode)
            {
                return Ok(());
            }
            if let Some(candidate) = Candidate::new(&run, dir) {
                if candidate.session != session || candidate.report_inode != inode {
                    return Ok(());
                }
                // Only invoke Claude once the files agree. Back off if the listing is still settling.
                if Instant::now() >= next_query
                    && let Some(live) = candidate.idle_worker(None)
                {
                    next_query = Instant::now() + retry;
                    retry = (retry * 2).min(Duration::from_secs(5));
                    match candidate.listed_worker(&live, Some(deadline)) {
                        Ok(ListedWorker::Gone) => return Ok(()),
                        Ok(ListedWorker::Idle) => {
                            if candidate.release(
                                &store,
                                &id,
                                &live,
                                (None, receipt::Source::AfterReport),
                                || Ok(true),
                                receipt::Observation::publish,
                            )? {
                                return Ok(());
                            }
                        }
                        Ok(ListedWorker::Settling) | Err(_) => {}
                    }
                }
            }
        }
        thread::sleep(Duration::from_millis(250));
    }
    Ok(())
}

enum ListedWorker {
    Idle,
    Settling,
    Gone,
}

struct Candidate<'a> {
    run: &'a Run,
    id: &'a str,
    session: &'a str,
    profile: Option<&'a Path>,
    config: PathBuf,
    report_inode: u64,
    report_at: u128,
}

impl<'a> Candidate<'a> {
    fn new(run: &'a Run, dir: &Path) -> Option<Self> {
        let Launch::Launched {
            native: Native::Claude { id, session_id, profile },
            intent: Intent::Running | Intent::Unconfirmed { .. },
        } = &run.launch
        else {
            return None;
        };
        if id.is_empty() || !id.bytes().all(|b| b.is_ascii_hexdigit()) || session_id.is_empty() {
            return None;
        }
        let report = store::nonempty_report_metadata(&dir.join(run.report_name()))?;
        let config = profile.clone().unwrap_or_else(|| process::home().join(".claude"));
        Some(Self {
            run,
            id,
            session: session_id,
            profile: profile.as_deref(),
            config,
            report_inode: report.ino(),
            report_at: epoch_ms(report.modified().ok()?)?,
        })
    }

    fn completed_at(&self) -> Option<u128> {
        let path = self.config.join("jobs").join(self.id).join("state.json");
        let job: Job = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        let Job { cwd, session_id, state, in_flight, self_wake, updated_at } = job;
        if cwd.as_os_str() != self.run.repo.as_os_str()
            || session_id != self.session
            || state != "done"
            || self_wake == Some(true)
            || in_flight.queued != 0
            || in_flight.tasks != 0
            || in_flight.drainable_monitors != 0
            || !in_flight.kinds.is_empty()
        {
            return None;
        }
        let time = OffsetDateTime::parse(&updated_at, &Rfc3339).ok()?;
        u128::try_from(time.unix_timestamp_nanos() / 1_000_000).ok()
    }

    fn live(&self, pid: u32) -> Option<Live> {
        let path = self.config.join("sessions").join(format!("{pid}.json"));
        let live: Live = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        (pid > 0
            && live.pid == pid
            && live.job_id == self.id
            && live.session_id == self.session
            && live.cwd.as_os_str() == self.run.repo.as_os_str())
        .then_some(live)
    }

    fn idle_since(&self, live: &Live, completed_at: u128) -> Option<u128> {
        let started_at = u128::from(live.started_at);
        let idle_at = u128::from(live.status_updated_at);
        (live.status == "idle" && started_at > 0 && started_at <= self.report_at && started_at <= idle_at)
            .then_some(idle_at.max(self.report_at).max(completed_at))
    }

    fn idle_worker(&self, cutoff: Option<u128>) -> Option<Live> {
        let completed_at = self.completed_at()?;
        if cutoff.is_some_and(|limit| self.report_at.max(completed_at) >= limit) {
            return None;
        }
        let mut sessions = self.config.join("sessions").read_dir().ok()?.filter_map(|entry| {
            let filename = entry.ok()?.file_name();
            let pid = filename.to_str()?.strip_suffix(".json")?.parse().ok()?;
            self.live(pid)
        });
        let live = sessions.next()?;
        if sessions.next().is_some() {
            return None;
        }
        let idle_since = self.idle_since(&live, completed_at)?;
        cutoff.is_none_or(|limit| idle_since < limit).then_some(live)
    }

    fn listed_worker(&self, live: &Live, deadline: Option<Instant>) -> Result<ListedWorker> {
        let listing = agents(self.profile, Path::new(JOB_CONTROL_DIR), deadline)?;
        let Some(agent) = listing.into_iter().find(|agent| agent.id == self.id) else {
            return Ok(ListedWorker::Settling);
        };
        if agent.session_id != self.session || Path::new(&agent.cwd).as_os_str() != self.run.repo.as_os_str() {
            return Ok(ListedWorker::Gone);
        }
        Ok(match (agent.state.as_str(), agent.status.as_deref(), agent.pid) {
            ("done", None, None) => ListedWorker::Gone,
            ("done", Some("idle"), Some(pid)) if pid == live.pid => ListedWorker::Idle,
            _ => ListedWorker::Settling,
        })
    }

    fn release(
        &self,
        store: &Store,
        id: &RunId,
        live: &Live,
        policy: (Option<u128>, receipt::Source),
        allowed: impl FnOnce() -> Result<bool>,
        record: impl FnOnce(receipt::Observation),
    ) -> Result<bool> {
        let dir = store.dir(id);
        let Some(lifecycle) = try_lock_lifecycle(&dir)? else { return Ok(false) };
        let (cutoff, source) = policy;
        let run = store.load(id)?;
        let Some(current) = Candidate::new(&run, &dir) else { return Ok(false) };
        if current.run.attempt != self.run.attempt
            || current.report_inode != self.report_inode
            || current.profile != self.profile
        {
            return Ok(false);
        }
        if !allowed()?
            || current.live(live.pid).as_ref() != Some(live)
            || current
                .completed_at()
                .and_then(|at| current.idle_since(live, at))
                .is_none_or(|at| cutoff.is_some_and(|limit| at >= limit))
            || store::nonempty_report_metadata(&dir.join(run.report_name()))
                .is_none_or(|report| report.ino() != current.report_inode)
        {
            return Ok(false);
        }
        // An ambiguous failure here may already have sent stop. Do not retry it.
        let (result, outcome) = receipt::observe(
            || {
                process::query(command(self.profile).current_dir(JOB_CONTROL_DIR).args(["stop", self.id]), None)
                    .map(drop)
            },
            || super::wait_for_exit(self.id, live.pid),
        );
        drop(lifecycle);
        if self.id.len() <= receipt::MAX_NATIVE_ID_BYTES {
            record(receipt::Observation::new(
                receipt::Request {
                    dir,
                    run_id: run.id,
                    attempt: run.attempt,
                    source,
                    native_id: self.id.to_owned(),
                    pid: live.pid,
                },
                outcome,
            ));
        }
        result
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Job {
    cwd: std::path::PathBuf,
    session_id: String,
    state: String,
    updated_at: String,
    in_flight: InFlight,
    self_wake: Option<bool>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InFlight {
    tasks: u64,
    queued: u64,
    kinds: Vec<String>,
    #[serde(default)]
    drainable_monitors: u64,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Live {
    pid: u32,
    job_id: String,
    session_id: String,
    cwd: std::path::PathBuf,
    status: String,
    started_at: u64,
    status_updated_at: u64,
}

fn epoch_ms(at: SystemTime) -> Option<u128> {
    Some(at.duration_since(SystemTime::UNIX_EPOCH).ok()?.as_millis())
}

#[cfg(target_os = "macos")]
pub fn pressure_sweep(store: &Store) -> Result<usize> {
    sweep(store, SystemTime::now(), || {
        let (stdout, _) =
            process::query(Command::new("/usr/sbin/sysctl").args(["-n", "kern.memorystatus_vm_pressure_level"]), None)?;
        // XNU exposes the libdispatch user-space levels (warning 2, critical 4).
        Ok(matches!(stdout.trim(), "2" | "4"))
    })
}

#[cfg(any(target_os = "macos", test))]
fn sweep(store: &Store, now: SystemTime, mut pressured: impl FnMut() -> Result<bool>) -> Result<usize> {
    if !pressured()? {
        return Ok(0);
    }
    ensure!(
        process::on_path("claude"),
        "claude is missing from PATH. Include its bin directory and Node.js if installed through npm"
    );
    let Some(cutoff) = now.checked_sub(Duration::from_secs(3600)).and_then(epoch_ms) else {
        return Ok(0);
    };
    let mut released = 0;
    let mut failures = vec![];
    let mut observations = Vec::new();
    const MAX_RECEIPTS_PER_SWEEP: usize = 32;
    let mut pressure_active = true;
    for id in store.runs()?.into_iter().flatten() {
        let dir = store.dir(&id);
        let Ok(run) = store.load(&id) else { continue };
        let Some(candidate) = Candidate::new(&run, &dir) else { continue };
        let Some(live) = candidate.idle_worker(Some(cutoff)) else { continue };
        let result = (|| -> Result<bool> {
            if !matches!(candidate.listed_worker(&live, None)?, ListedWorker::Idle) {
                return Ok(false);
            }
            candidate.release(
                store,
                &id,
                &live,
                (Some(cutoff), receipt::Source::PressureSweep),
                || {
                    pressure_active = pressured()?;
                    Ok(pressure_active)
                },
                |observation| {
                    if observations.len() < MAX_RECEIPTS_PER_SWEEP {
                        observations.push(observation);
                    }
                },
            )
        })();
        match result {
            Ok(true) => released += 1,
            Ok(false) => {}
            Err(error) => failures.push(format!("run {id}: {error:#}")),
        }
        if !pressure_active {
            break;
        }
    }
    for observation in observations {
        observation.publish();
    }
    if !failures.is_empty() {
        bail!("Released {released} Claude workers. Sweep could not finish some checks:\n{}", failures.join("\n"));
    }
    Ok(released)
}

#[cfg(test)]
mod tests;
