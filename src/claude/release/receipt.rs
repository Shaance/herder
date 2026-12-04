// Private historical diagnostics. The writer has no authority over release.
use crate::process::{QueryExit, QueryTimeout};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    num::NonZeroU32,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::SystemTime,
};

const MAX_ENTRIES: usize = 4;
pub(super) const MAX_NATIVE_ID_BYTES: usize = 128;
const MAX_BYTES: usize = 8 * 1024;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Source {
    AfterReport,
    PressureSweep,
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Self::AfterReport => "after report",
            Self::PressureSweep => "pressure sweep",
        }
    }
}

pub(super) struct Request {
    pub dir: PathBuf,
    pub run_id: String,
    pub attempt: NonZeroU32,
    pub source: Source,
    pub native_id: String,
    pub pid: u32,
}

#[derive(Deserialize, Serialize)]
struct Entry {
    version: u8,
    run_id: String,
    attempt: NonZeroU32,
    source: Source,
    requested_native_id: String,
    requested_pid: u32,
    time: Stamp,
    reply: Reply,
    postcondition: Postcondition,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Reply {
    Acknowledged,
    Error { class: ErrorClass, exit_code: Option<i32> },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ErrorClass {
    Exit,
    Timeout,
    Io,
    Unknown,
}

impl Reply {
    fn error(error: &anyhow::Error) -> Self {
        let (class, exit_code) = if let Some(exit) = error.downcast_ref::<QueryExit>() {
            (ErrorClass::Exit, exit.code)
        } else if error.is::<QueryTimeout>() {
            (ErrorClass::Timeout, None)
        } else if error.is::<io::Error>() {
            (ErrorClass::Io, None)
        } else {
            (ErrorClass::Unknown, None)
        };
        Self::Error { class, exit_code }
    }
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Postcondition {
    RequestedPidAbsentObserved,
    WaitError,
    NotChecked,
}

#[derive(Deserialize, Serialize)]
struct Stamp {
    boot_session_uuid: Option<String>,
    continuous_ns: Option<u64>,
    unix_ms: Option<u128>,
}

impl Stamp {
    fn now() -> Self {
        let (boot_session_uuid, continuous_ns) = platform_stamp();
        Self { boot_session_uuid, continuous_ns, unix_ms: super::epoch_ms(SystemTime::now()) }
    }
}

#[cfg(all(target_os = "macos", not(test)))]
fn platform_stamp() -> (Option<String>, Option<u64>) {
    #[repr(C)]
    struct Timebase {
        numer: u32,
        denom: u32,
    }
    unsafe extern "C" {
        fn mach_continuous_time() -> u64;
        fn mach_timebase_info(info: *mut Timebase) -> libc::c_int;
    }
    let mut boot = [0u8; 37];
    let mut len = boot.len();
    // SAFETY: the buffer holds the advertised byte length and the query is read-only.
    let result = unsafe {
        libc::sysctlbyname(
            c"kern.bootsessionuuid".as_ptr(),
            boot.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let boot = (result == 0
        && len == boot.len()
        && boot[36] == 0
        && boot[..36]
            .iter()
            .enumerate()
            .all(|(i, b)| if matches!(i, 8 | 13 | 18 | 23) { *b == b'-' } else { b.is_ascii_hexdigit() }))
    .then(|| String::from_utf8_lossy(&boot[..36]).into_owned());
    let mut scale = Timebase { numer: 0, denom: 0 };
    // SAFETY: mach_timebase_info receives one writable value. The clock takes no arguments.
    let continuous = if unsafe { mach_timebase_info(&mut scale) } == 0 && scale.numer > 0 && scale.denom > 0 {
        u64::try_from(u128::from(unsafe { mach_continuous_time() }) * u128::from(scale.numer) / u128::from(scale.denom))
            .ok()
    } else {
        None
    };
    (boot, continuous)
}

#[cfg(any(not(target_os = "macos"), test))]
fn platform_stamp() -> (Option<String>, Option<u64>) {
    (None, None)
}

struct Receipt {
    bytes: Vec<u8>,
    entries: Vec<Entry>,
}

impl Receipt {
    fn read(path: &Path, run_id: &str, attempt: NonZeroU32) -> Result<Option<Self>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
            .open(path)
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(owner_private(&file.metadata()?), "receipt is not owner-private");
        let mut bytes = Vec::new();
        file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= MAX_BYTES, "receipt is oversized");
        let entries: Vec<Entry> = serde_json::from_slice(&bytes)?;
        ensure!(entries.len() <= MAX_ENTRIES, "receipt holds too many entries");
        ensure!(
            entries.iter().all(|entry| entry.version == 1 && entry.run_id == run_id && entry.attempt == attempt),
            "receipt identity mismatch"
        );
        Ok(Some(Self { bytes, entries }))
    }

    fn append(&mut self, path: &Path, dir: &Path, entry: &Entry) -> Result<()> {
        // Change only the closing array delimiter. Earlier entry bytes stay exact.
        let closing = self
            .bytes
            .iter()
            .rposition(|byte| !byte.is_ascii_whitespace())
            .filter(|index| self.bytes[*index] == b']')
            .ok_or_else(|| anyhow::anyhow!("receipt is not an array"))?;
        self.bytes.truncate(closing);
        if !self.entries.is_empty() {
            self.bytes.push(b',');
        }
        serde_json::to_writer(&mut self.bytes, entry)?;
        self.bytes.extend_from_slice(b"]\n");
        ensure!(self.bytes.len() <= MAX_BYTES, "receipt is oversized");
        // Use the same private atomic publication pattern as the report hook.
        let mut pending = tempfile::NamedTempFile::new_in(dir)?;
        pending.write_all(&self.bytes)?;
        pending.as_file().sync_all()?;
        pending.persist(path)?;
        fs::File::open(dir)?.sync_all()?;
        Ok(())
    }
}

fn receipt_path(dir: &Path, attempt: NonZeroU32) -> PathBuf {
    dir.join(format!("release-receipt-{attempt}.json"))
}

fn owner_private(metadata: &fs::Metadata) -> bool {
    // SAFETY: geteuid takes no arguments.
    metadata.is_file() && metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o077 == 0
}

fn try_receipt_lock(path: &Path) -> Result<Option<fs::File>> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path.with_extension("lock"))?;
    ensure!(owner_private(&file.metadata()?), "receipt lock is not owner-private");
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error.into()),
    }
}

pub(super) struct Outcome {
    reply: Reply,
    postcondition: Postcondition,
}

pub(super) struct Observation {
    request: Request,
    outcome: Outcome,
}

impl Observation {
    pub(super) fn new(request: Request, outcome: Outcome) -> Self {
        Self { request, outcome }
    }

    pub(super) fn publish(self) {
        let _ = self.write();
    }

    fn write(self) -> Result<()> {
        let Self { request, outcome } = self;
        let path = receipt_path(&request.dir, request.attempt);
        let Some(_lock) = try_receipt_lock(&path)? else { return Ok(()) };
        let mut receipt = Receipt::read(&path, &request.run_id, request.attempt)?
            .unwrap_or_else(|| Receipt { bytes: b"[]".to_vec(), entries: Vec::new() });
        ensure!(receipt.entries.len() < MAX_ENTRIES, "receipt limit reached");
        let entry = Entry {
            version: 1,
            run_id: request.run_id,
            attempt: request.attempt,
            source: request.source,
            requested_native_id: request.native_id,
            requested_pid: request.pid,
            time: Stamp::now(),
            reply: outcome.reply,
            postcondition: outcome.postcondition,
        };
        receipt.append(&path, &request.dir, &entry)
    }
}

pub(super) fn observe(stop: impl FnOnce() -> Result<()>, wait: impl FnOnce() -> Result<()>) -> (Result<bool>, Outcome) {
    // Collect only return values while the lifecycle lock is held.
    let (result, reply, postcondition) = match stop() {
        Ok(()) => {
            let exit = wait();
            let observed =
                if exit.is_ok() { Postcondition::RequestedPidAbsentObserved } else { Postcondition::WaitError };
            (exit.map(|()| true), Reply::Acknowledged, observed)
        }
        Err(error) => {
            let reply = Reply::error(&error);
            (Err(error), reply, Postcondition::NotChecked)
        }
    };
    (result, Outcome { reply, postcondition })
}

pub(crate) fn historical_lines(dir: &Path, run_id: &str, attempt: NonZeroU32) -> Vec<String> {
    let mut lines = match Receipt::read(&receipt_path(dir, attempt), run_id, attempt) {
        Ok(Some(receipt)) if !receipt.entries.is_empty() => {
            let mut lines = receipt
                .entries
                .iter()
                .map(|entry| {
                    let description = match (&entry.reply, &entry.postcondition) {
                        (Reply::Acknowledged, Postcondition::RequestedPidAbsentObserved) => {
                            "acknowledged; requested PID absence observed"
                        }
                        (Reply::Acknowledged, _) => "acknowledged; absence not observed",
                        (Reply::Error { .. }, _) => "stop may have been delivered",
                    };
                    format!("{}: {description}", entry.source.label())
                })
                .collect::<Vec<_>>();
            if receipt.entries.len() == MAX_ENTRIES {
                lines.push("receipt limit reached; later dispatches may be unrecorded".to_owned());
            }
            lines
        }
        Ok(_) => vec!["no historical release evidence; issuance and outcome unknown".to_owned()],
        Err(_) => vec!["historical record unavailable; issuance and outcome unknown".to_owned()],
    };
    lines.push("historical record; coverage: lower bound".to_owned());
    lines.push("generation stopped: unknown; current liveness: unknown".to_owned());
    lines
}

#[cfg(test)]
mod tests;
