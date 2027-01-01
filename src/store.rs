use crate::{domain::Run, process::home};
use anyhow::{Context, Result, anyhow, ensure};
use std::{
    env, fmt, fs,
    io::{ErrorKind, Read},
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

pub struct RunId(String);

impl RunId {
    fn parse(value: &str) -> Option<Self> {
        (!value.is_empty() && value.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
            .then(|| Self(value.to_owned()))
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

pub struct Store {
    root: String,
}

#[derive(Debug)]
pub struct ScopedNotFound;

impl fmt::Display for ScopedNotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("could not find this run in the configured directory")
    }
}

impl std::error::Error for ScopedNotFound {}

pub struct LockedRun {
    pub dir: PathBuf,
    pub root: PathBuf,
    _lock: fs::File,
}

/// How [`LockedRun::try_acquire`] opens the run lock. Publishing creates the lock file and
/// holds it exclusively; observing shares an existing lock read-only, so it never creates a
/// lock file in a foreign or damaged run directory.
#[derive(Clone, Copy)]
pub(crate) enum Acquire {
    Write,
    Read,
}

impl LockedRun {
    fn try_acquire(dir: PathBuf, root: &Path, acquire: Acquire) -> Result<Option<Self>> {
        let path = dir.join("run.lock");
        let file = match acquire {
            Acquire::Write => {
                fs::OpenOptions::new().create(true).read(false).write(true).truncate(false).open(&path)?
            }
            Acquire::Read => match fs::OpenOptions::new().read(true).open(&path) {
                Ok(file) => file,
                Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            },
        };
        let locked = match acquire {
            Acquire::Write => file.try_lock(),
            Acquire::Read => file.try_lock_shared(),
        };
        match locked {
            Ok(()) => Ok(Some(Self { dir, root: root.to_owned(), _lock: file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(error)) => Err(error.into()),
        }
    }
    pub fn load(&self) -> Result<Run> {
        load(&self.dir)
    }
    pub fn save(&self, run: &Run) -> Result<()> {
        atomic(&self.dir.join("run.json"), &serde_json::to_vec_pretty(run)?)
    }
}

/// A run directory this process created and has not published. Dropping one removes the
/// directory, so a dispatch that fails before publishing leaves no run record behind;
/// [`Staged::into_locked`] and [`Store::publish`] hand the live [`LockedRun`] back instead. The
/// discard decision is therefore only expressible while a run is unpublished: a published run
/// can never be discarded on drop.
pub struct Staged {
    locked: LockedRun,
    removal: Removal,
}

/// Who removes an unpublished staging directory when its guard is dropped.
#[derive(Clone, Copy)]
enum Removal {
    /// No request receipt names this directory: dropping the guard removes it.
    Discard,
    /// A request receipt may name it, so the directory has to outlive this process.
    Keep,
}

impl Staged {
    fn new(locked: LockedRun) -> Self {
        Self { locked, removal: Removal::Discard }
    }

    /// Keeps the staging directory after this process ends: a dispatch request receipt may
    /// already name the run it holds.
    pub fn keep(&mut self) {
        self.removal = Removal::Keep;
    }
    /// Ends the staging guard and returns the lock on the directory as it stands, so the
    /// caller decides the directory's fate.
    fn into_locked(self) -> LockedRun {
        let guard = std::mem::ManuallyDrop::new(self);
        // SAFETY: `guard` suppresses `Staged::drop`, so the directory is not removed and the
        // lock is moved out exactly once, becoming the returned value's owner.
        unsafe { std::ptr::read(&guard.locked) }
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // A panic leaves the staged input in place for inspection.
        if !std::thread::panicking() && matches!(self.removal, Removal::Discard) {
            let _ = fs::remove_dir_all(&self.locked.dir);
        }
    }
}

impl std::ops::Deref for Staged {
    type Target = LockedRun;
    fn deref(&self) -> &LockedRun {
        &self.locked
    }
}

/// What a scoped read of one run found: the run record together with the lock it was read
/// under, without a second `Option` deciding whether the lock is there.
pub enum ScopedRun {
    /// Nothing in this scope: the run is absent, unreadable, or outside the scope filter.
    Missing,
    /// In scope, read without `run.lock`: another Herder command holds it, so the record is
    /// evidence only.
    Unlocked(Run),
    /// In scope, with this reader holding `run.lock`.
    Locked(LockedRun, Run),
}

impl ScopedRun {
    /// The record and, when this reader owns it, the lock it was read under.
    pub fn required(self) -> Result<(Option<LockedRun>, Run)> {
        match self {
            Self::Missing => Err(ScopedNotFound.into()),
            Self::Unlocked(run) => Ok((None, run)),
            Self::Locked(lock, run) => Ok((Some(lock), run)),
        }
    }
}
impl Store {
    pub fn new() -> Result<Self> {
        Self::at(std::path::absolute(
            env::var_os("HERDER_STATE_DIR").map(PathBuf::from).unwrap_or_else(|| home().join(".local/state/herder")),
        )?)
    }
    pub fn at(root: PathBuf) -> Result<Self> {
        let root = root
            .into_os_string()
            .into_string()
            .map_err(|_| anyhow!("Herder state directory path contains invalid UTF-8 characters"))?;
        Ok(Self { root })
    }
    pub fn root(&self) -> &Path {
        Path::new(&self.root)
    }
    pub fn root_text(&self) -> &str {
        &self.root
    }
    /// Text path of `name` inside the run directory, joined like `Path::join`.
    pub fn run_file(&self, id: &RunId, name: &str) -> String {
        let separator = if self.root.ends_with('/') { "" } else { "/" };
        format!("{}{separator}runs/{}/{name}", self.root, id.0)
    }
    pub fn from_run_dir(dir: &Path) -> Result<(Self, RunId)> {
        ensure!(dir.is_absolute(), "--run-dir must be an absolute path");
        let canonical = dir.canonicalize().with_context(|| format!("run directory {}", dir.display()))?;
        ensure!(canonical.as_os_str() == dir.as_os_str(), "--run-dir must be canonical: {}", canonical.display());
        let id = dir.file_name().and_then(|name| name.to_str()).and_then(RunId::parse);
        let root = dir.parent().filter(|path| path.file_name().is_some_and(|name| name == "runs"));
        match (id, root.and_then(Path::parent)) {
            (Some(id), Some(root)) => Ok((Self::at(root.to_path_buf())?, id)),
            _ => anyhow::bail!("--run-dir must name a directory under <state>/runs"),
        }
    }
    pub fn resolve(&self, value: &str) -> Result<RunId> {
        if let Some(id) = RunId::parse(value)
            && self.dir(&id).is_dir()
        {
            return Ok(id);
        }
        let mut matches = vec![];
        let mut similar = vec![];
        for id in self.runs()?.into_iter().flatten() {
            if let Ok(run) = self.load(&id) {
                if run.name == value {
                    matches.push(id);
                } else if run.name.contains(value) {
                    similar.push(format!("{id} ({})", run.name.escape_debug()));
                }
            }
        }
        ensure!(
            matches.len() == 1,
            "run {value:?}: {} matches; {}",
            matches.len(),
            match (matches.is_empty(), similar.is_empty()) {
                (false, _) =>
                    format!("candidates: {}", matches.iter().map(|id| id.0.as_str()).collect::<Vec<_>>().join(", ")),
                (true, false) => format!("similar names: {}", similar.join(", ")),
                (true, true) => "list runs with `herder ls`".into(),
            }
        );
        Ok(matches.remove(0))
    }

    pub fn observation_id(&self, value: &str, scoped: bool) -> Result<RunId> {
        if !scoped {
            return self.resolve(value);
        }
        let id = RunId::parse(value).ok_or(ScopedNotFound)?;
        self.run_dirs()?;
        Ok(id)
    }

    pub fn load_in_repo(&self, id: &RunId, repo: &Path) -> Result<Run> {
        self.load(id).ok().filter(|run| run.matches_repo(repo)).ok_or_else(|| ScopedNotFound.into())
    }

    pub fn read_for_observation(&self, id: &RunId, repo: Option<&Path>, goal: Option<&str>) -> Result<ScopedRun> {
        self.read_scoped(id, repo, goal, Acquire::Write)
    }

    pub fn read_snapshot(&self, id: &RunId, repo: &Path, goal: &str) -> Result<ScopedRun> {
        self.read_scoped(id, Some(repo), Some(goal), Acquire::Read)
    }

    /// Reads `id` with its scope check before any lock is opened, so a scoped read never creates
    /// `run.lock` in a foreign or damaged directory. The record is reloaded under the lock it
    /// returns, so a caller that saves cannot overwrite a concurrent observation.
    fn read_scoped(&self, id: &RunId, repo: Option<&Path>, goal: Option<&str>, acquire: Acquire) -> Result<ScopedRun> {
        let matches = |run: &Run| {
            repo.is_none_or(|repo| run.matches_repo(repo)) && goal.is_none_or(|goal| run.goal.as_deref() == Some(goal))
        };
        let load = || self.load(id).map_err(|error| if repo.is_some() { ScopedNotFound.into() } else { error });
        // Opening a lock can create the lock file. Check the scope before doing so.
        let preview = if repo.is_some() {
            let run = load()?;
            if !matches(&run) {
                return Ok(ScopedRun::Missing);
            }
            Some(run)
        } else {
            None
        };
        let lock = LockedRun::try_acquire(self.dir(id), self.root(), acquire).with_context(|| format!("run {id}"))?;
        let run = match (lock.is_some(), preview) {
            (false, Some(run)) => run,
            _ => {
                let run = load()?;
                if !matches(&run) {
                    return Ok(ScopedRun::Missing);
                }
                run
            }
        };
        Ok(match lock {
            Some(lock) => ScopedRun::Locked(lock, run),
            None => ScopedRun::Unlocked(run),
        })
    }
    pub fn dir(&self, id: &RunId) -> PathBuf {
        self.root().join("runs").join(&id.0)
    }
    pub fn create(&self) -> Result<(RunId, Staged)> {
        fs::create_dir_all(self.root().join("runs"))?;
        let mut random = fs::File::open("/dev/urandom")?;
        loop {
            let mut bytes = [0; 2];
            random.read_exact(&mut bytes)?;
            let (y, mo, d, h, mi, s) = utc(SystemTime::now());
            let id = RunId(format!("{y:04}{mo:02}{d:02}-{h:02}{mi:02}{s:02}-{:02x}{:02x}", bytes[0], bytes[1]));
            if let Some(locked) = self.stage(&id)? {
                return Ok((id, Staged::new(locked)));
            }
        }
    }

    fn stage(&self, id: &RunId) -> Result<Option<LockedRun>> {
        let dir = self.root().join("runs").join(format!(".{id}.pending"));
        match fs::create_dir(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::AlreadyExists => return Ok(None),
            Err(error) => return Err(error.into()),
        }
        // Once this staging name is ours, no other allocator can publish this candidate.
        match fs::symlink_metadata(self.dir(id)) {
            Ok(_) => {
                fs::remove_dir(&dir)?;
                return Ok(None);
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(Some(LockedRun::try_acquire(dir, self.root(), Acquire::Write)?.context("new run is already locked")?))
    }
    /// Publishes a staged directory at `dir`, handing back the live lock on the published run.
    /// The staging guard ends here, so no later failure can discard a published run.
    pub fn publish(&self, staged: Staged, run: &Run, dir: &Path) -> Result<LockedRun> {
        staged.save(run)?;
        fs::rename(&staged.locked.dir, dir)?;
        let mut locked = staged.into_locked();
        locked.dir = dir.to_owned();
        Ok(locked)
    }
    pub fn lock(&self, id: &RunId) -> Result<LockedRun> {
        self.lock_until(id, None)
    }
    pub fn lock_until(&self, id: &RunId, deadline: Option<Instant>) -> Result<LockedRun> {
        let lock_limit = Instant::now() + Duration::from_secs(2);
        let (deadline, timeout) = match deadline {
            Some(end) if end <= lock_limit => (end, "verification deadline elapsed"),
            _ => (lock_limit, "timed out after 2s"),
        };
        loop {
            if let Some(locked) = self.try_lock(id)? {
                return Ok(locked);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            ensure!(!remaining.is_zero(), "run {id} busy: {timeout} waiting for run.lock");
            std::thread::sleep(Duration::from_millis(20).min(remaining));
        }
    }
    pub fn try_lock(&self, id: &RunId) -> Result<Option<LockedRun>> {
        LockedRun::try_acquire(self.dir(id), self.root(), Acquire::Write).with_context(|| format!("run {id}"))
    }
    pub fn load(&self, id: &RunId) -> Result<Run> {
        load(&self.dir(id))
    }
    pub fn runs(&self) -> Result<Vec<Result<RunId, String>>> {
        let Some(entries) = self.run_dirs()? else {
            return Ok(vec![]);
        };
        let mut runs = vec![];
        for entry in entries {
            let entry = entry?;
            if entry.file_type()?.is_dir() && !entry.file_name().to_string_lossy().starts_with('.') {
                runs.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
        runs.sort();
        Ok(runs.into_iter().map(|name| RunId::parse(&name).ok_or(name)).collect())
    }

    fn run_dirs(&self) -> Result<Option<fs::ReadDir>> {
        match fs::read_dir(self.root().join("runs")) {
            Ok(entries) => Ok(Some(entries)),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("cannot read Herder runs directory"),
        }
    }
}
pub fn load(dir: &Path) -> Result<Run> {
    let path = dir.join("run.json");
    let run: Run = serde_json::from_slice(&fs::read(&path).with_context(|| path.display().to_string())?)
        .with_context(|| path.display().to_string())?;
    ensure!(Some(run.id.as_ref()) == dir.file_name(), "{}: identity mismatch", path.display());
    Ok(run)
}
pub fn atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    let temp = path.with_extension("tmp");
    fs::write(&temp, bytes)?;
    fs::rename(temp, path)?;
    Ok(())
}
pub fn timestamp() -> String {
    timestamp_at(SystemTime::now())
}
pub fn timestamp_at(clock: SystemTime) -> String {
    let (y, mo, d, h, mi, s) = utc(clock);
    format!("{y:04}-{mo:02}-{d:02}T{h:02}:{mi:02}:{s:02}Z")
}
fn utc(clock: SystemTime) -> (i32, u8, u8, u8, u8, u8) {
    let secs = clock.duration_since(SystemTime::UNIX_EPOCH).expect("clock after 1970").as_secs();
    let date = time::OffsetDateTime::from_unix_timestamp(secs.try_into().expect("clock outside supported range"))
        .expect("clock outside supported range");
    (date.year(), u8::from(date.month()), date.day(), date.hour(), date.minute(), date.second())
}
#[derive(Debug)]
pub struct RepoNotRoot(PathBuf);

impl std::fmt::Display for RepoNotRoot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "--repo must be the repository root: {}", self.0.display())
    }
}

impl std::error::Error for RepoNotRoot {}

pub fn repo(path: &Path) -> Result<PathBuf> {
    let path = directory(path)?;
    let top = crate::process::checked(
        std::process::Command::new("git").arg("-C").arg(&path).args(["rev-parse", "--show-toplevel"]),
    );
    if let Ok(top) = top {
        let top = fs::canonicalize(top.trim())?;
        ensure!(top == path, RepoNotRoot(top));
    }
    Ok(path)
}

pub fn directory(path: &Path) -> Result<PathBuf> {
    let path = fs::canonicalize(path)?;
    ensure!(path.is_dir(), "repo must be a directory");
    Ok(path)
}
pub fn report(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(content) => Ok(Some(content)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

pub fn nonempty_report_metadata(path: &Path) -> Option<fs::Metadata> {
    fs::metadata(path).ok().filter(|file| file.is_file() && file.len() > 0)
}

/// Resolve symlinks in existing parents even when the final path does not exist yet.
pub fn resolve_path(path: &Path) -> Result<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        if component == std::path::Component::ParentDir {
            resolved.pop();
            continue;
        }
        resolved.push(component);
        match fs::symlink_metadata(&resolved) {
            Ok(_) => resolved = resolved.canonicalize()?,
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("resolve protected path"),
        }
    }
    Ok(resolved)
}

pub fn require_external_state(repo: &Path, state_dir: &Path) -> Result<()> {
    ensure!(!resolve_path(state_dir)?.starts_with(repo), "the Herder state directory must be outside the checkout");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staging_never_reuses_a_published_or_reserved_candidate() {
        let temp = tempfile::tempdir().unwrap();
        let store = Store::at(temp.path().into()).unwrap();
        let id = RunId("20261126-163000-abcd".into());
        fs::create_dir_all(store.dir(&id)).unwrap();
        let pending = store.root().join("runs/.20261126-163000-abcd.pending");
        assert!(store.stage(&id).unwrap().is_none());
        assert!(!pending.exists());
        fs::remove_dir(store.dir(&id)).unwrap();
        let staged = store.stage(&id).unwrap().unwrap();
        assert_eq!(staged.dir, pending);
        drop(staged);
        assert!(store.stage(&id).unwrap().is_none());
        assert!(pending.is_dir());
    }

    #[test]
    fn utc_preserves_calendar_boundaries_and_truncates_to_seconds() {
        for (secs, expected) in [
            (0, (1970, 1, 1, 0, 0, 0)),
            (86_399, (1970, 1, 1, 23, 59, 59)),
            (86_400, (1970, 1, 2, 0, 0, 0)),
            (68_169_600, (1972, 2, 29, 0, 0, 0)),
            (951_782_400, (2000, 2, 29, 0, 0, 0)),
            (951_868_800, (2000, 3, 1, 0, 0, 0)),
            (4_107_542_399, (2100, 2, 28, 23, 59, 59)),
            (4_107_542_400, (2100, 3, 1, 0, 0, 0)),
            (13_574_563_200, (2400, 2, 29, 0, 0, 0)),
            (253_402_300_799, (9999, 12, 31, 23, 59, 59)),
        ] {
            assert_eq!(utc(SystemTime::UNIX_EPOCH + Duration::new(secs, 999_999_999)), expected, "{secs}");
        }
    }

    #[test]
    #[should_panic(expected = "clock after 1970")]
    fn utc_rejects_pre_epoch_clocks() {
        utc(SystemTime::UNIX_EPOCH - Duration::from_nanos(1));
    }
}
