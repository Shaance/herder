//! `herder gc`: reclaim disk space from settled runs and orphan session stores.
//!
//! Compaction removes only artifacts nothing reads back: session checkpoints whose attempt has
//! settled usage, stderr logs of finished runs, a script copy of the brief when `input.md` holds
//! the same bytes, and unreferenced Vibe session stores. Everything else in a run directory
//! stays, so `status`, `resume --request-id` and usage accounting keep working, and a retained
//! run's `vibe-sessions/unified/<session-id>` store is never deleted from under it.

use crate::{
    claude,
    domain::{AttemptUsage, Executor, Launch, Native, Run, ScriptNative, State},
    store::{RunId, Store},
    usage,
};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufRead, BufReader, ErrorKind},
    num::NonZeroU32,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Age floor: a session store or vanished receipt younger than this may belong to a launch
/// whose recorded identity is not written yet.
const MIN_ORPHAN_AGE: Duration = Duration::from_secs(300);
/// Bound on one candidate's passive observation.
const OBSERVE_BUDGET: Duration = Duration::from_secs(2);

pub(crate) struct Options {
    pub older_than: Duration,
    pub keep: usize,
    pub prune_runs: bool,
    pub dry_run: bool,
    pub force: bool,
}

#[derive(Serialize)]
pub(crate) struct Report {
    pub dry_run: bool,
    pub prune_runs: bool,
    pub runs_compacted: usize,
    pub runs_pruned: usize,
    pub sessions_pruned: usize,
    pub requests_pruned: usize,
    pub skipped_live: usize,
    pub skipped_worktree: usize,
    pub skipped_referenced: usize,
    pub bytes_reclaimed: u64,
    pub errors: Vec<String>,
}

/// One planned removal: the variant owns the syscall and which report counter moves, so neither
/// a file that counts as a session nor a directory that does is representable.
enum Removal {
    /// A `vibe-sessions/unified/<id>` store, counted apart from run-directory deletions.
    Session(PathBuf),
    Dir(PathBuf),
    File(PathBuf),
}

impl Removal {
    fn path(&self) -> &Path {
        match self {
            Self::Session(path) | Self::Dir(path) | Self::File(path) => path,
        }
    }
}

/// Why a candidate was left alone.
enum Gate {
    Live,
    Worktree,
    Referenced,
}

/// Parse `<N><s|m|h|d|w>`, for example `30m`, `7d` or `2w`.
pub(crate) fn parse_duration(text: &str) -> Result<Duration, String> {
    let invalid = || format!("invalid duration {text:?}: expected <N><s|m|h|d|w>, for example 7d");
    let unit = text.chars().last().ok_or_else(invalid)?;
    let scale = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3_600,
        'd' => 86_400,
        'w' => 604_800,
        _ => return Err(invalid()),
    };
    let number = &text[..text.len() - unit.len_utf8()];
    if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid());
    }
    number.parse::<u64>().ok().and_then(|value| value.checked_mul(scale)).map(Duration::from_secs).ok_or_else(invalid)
}

/// Run one pass. The caller renders the report and exits non-zero when it carries errors.
pub(crate) fn run(store: &Store, options: &Options) -> Result<Report> {
    let mut gc = Gc {
        store,
        options,
        referenced: referenced_runs(store)?,
        pruned: BTreeSet::new(),
        report: Report {
            dry_run: options.dry_run,
            prune_runs: options.prune_runs,
            runs_compacted: 0,
            runs_pruned: 0,
            sessions_pruned: 0,
            requests_pruned: 0,
            skipped_live: 0,
            skipped_worktree: 0,
            skipped_referenced: 0,
            bytes_reclaimed: 0,
            errors: Vec::new(),
        },
    };
    for id in gc.candidates()? {
        if let Err(error) = gc.process(&id) {
            gc.report.errors.push(format!("run {id}: {error:#}"));
        }
    }
    gc.sweep_sessions()?;
    if options.prune_runs {
        gc.prune_receipts()?;
    }
    Ok(gc.report)
}

struct Gc<'a> {
    store: &'a Store,
    options: &'a Options,
    /// Run ids a protected writer slot or a goal link named when the pass started.
    referenced: BTreeSet<String>,
    /// Run ids this pass prunes, or would prune on a dry run.
    pruned: BTreeSet<String>,
    report: Report,
}

impl Gc<'_> {
    /// Runs older than `--older-than` that are also outside the newest `--keep`, newest first.
    fn candidates(&mut self) -> Result<Vec<RunId>> {
        let now = unix_now();
        let mut entries: Vec<(u64, String, RunId)> = Vec::new();
        for id in self.store.runs()? {
            let id = match id {
                Ok(id) => id,
                Err(name) => {
                    self.report.errors.push(format!("runs/{name}: invalid run id"));
                    continue;
                }
            };
            match self.store.load(&id).map(|run| unix_seconds(&run.created_at)) {
                Ok(Some(created)) => entries.push((created, id.to_string(), id)),
                Ok(None) => self.report.errors.push(format!("run {id}: unreadable created_at")),
                Err(error) => self.report.errors.push(format!("run {id}: {error:#}")),
            }
        }
        entries.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| right.1.cmp(&left.1)));
        let threshold = self.options.older_than.as_secs();
        Ok(entries
            .into_iter()
            .skip(self.options.keep)
            .filter(|(created, ..)| now.saturating_sub(*created) >= threshold)
            .map(|(.., id)| id)
            .collect())
    }

    fn process(&mut self, id: &RunId) -> Result<()> {
        let dir = self.store.dir(id);
        let dry = self.options.dry_run;
        let loaded = self.store.load(id)?;
        // Lifecycle lock first, then run.lock; declaration order makes run.lock drop first.
        let _lifecycle = match loaded.launch.target().executor() == Executor::Claude {
            true if dry => {
                if lock_held(&dir, "claude-worker.lock", false) {
                    return self.gate(Gate::Live);
                }
                None
            }
            true => match claude::try_lock_lifecycle(&dir)? {
                Some(lock) => Some(lock),
                None => return self.gate(Gate::Live),
            },
            false => None,
        };
        // A dry run probes the lock files a real pass would hold, without creating any.
        let locked = if dry {
            if lock_held(&dir, "run.lock", false) {
                return self.gate(Gate::Live);
            }
            None
        } else {
            match self.store.try_lock(id)? {
                Some(locked) => Some(locked),
                None => return self.gate(Gate::Live),
            }
        };
        let mut run = match &locked {
            Some(locked) => locked.load()?,
            None => loaded,
        };
        // One passive, recorded-path observation for both paths: it writes nothing, so a preview
        // cannot classify a run differently from the pass that follows it.
        let state = crate::runs::observe_snapshot(&mut run, &dir, Instant::now() + OBSERVE_BUDGET).state();
        if matches!(state, State::Starting | State::Running | State::Blocked) {
            return self.gate(Gate::Live);
        }
        // An unsettled or unknown run, an active managed worktree, a pending Claude trust entry and
        // a run still referenced by a writer slot or goal link are never reclaimed, forced or not.
        let settled = matches!(state, State::Finished | State::Failed | State::Stopped)
            && matches!(run.launch, Launch::Launched { .. } | Launch::Failed { .. });
        if !settled {
            return self.gate(Gate::Live);
        }
        let worktree =
            run.worktree.as_ref().is_some_and(|worktree| worktree.active || worktree.claude_trust_file.is_some());
        if worktree {
            return self.gate(Gate::Worktree);
        }
        if self.referenced.contains(&run.id) {
            return self.gate(Gate::Referenced);
        }
        if self.options.prune_runs { self.prune(&dir, &run) } else { self.compact(&dir, &run, state) }
    }

    /// Count a skipped candidate; `Ok(())` so a guard clause stays a one-line early return.
    fn gate(&mut self, gate: Gate) -> Result<()> {
        match gate {
            Gate::Live => self.report.skipped_live += 1,
            Gate::Worktree => self.report.skipped_worktree += 1,
            Gate::Referenced => self.report.skipped_referenced += 1,
        }
        Ok(())
    }

    fn prune(&mut self, dir: &Path, run: &Run) -> Result<()> {
        // A `work link` or writer slot claim can land after candidate selection; while run.lock
        // is held, re-read the references so a run that just became referenced is never deleted.
        if referenced_runs(self.store)?.contains(&run.id) {
            return self.gate(Gate::Referenced);
        }
        // Rename first so the run disappears from Store::runs(), ls and status in one step.
        let path = if self.options.dry_run {
            dir.to_owned()
        } else {
            let hidden = dir.with_file_name(format!(".{}.gc.{}", run.id, std::process::id()));
            fs::rename(dir, &hidden).with_context(|| format!("hide {}", dir.display()))?;
            hidden
        };
        self.reclaim(Removal::Dir(path))?;
        self.report.runs_pruned += 1;
        self.pruned.insert(run.id.clone());
        Ok(())
    }

    fn compact(&mut self, dir: &Path, run: &Run, state: State) -> Result<()> {
        // Only a settled attempt's usage supersedes its evidence; an attempt whose usage is still
        // unknown keeps every artifact, so `usage` keeps reading the same record either way.
        let Some(previewed) = usage::preview(run, dir, state) else {
            return Ok(());
        };
        let attempt = run.launch_attempt();
        let settled = |number: NonZeroU32| -> bool {
            let entry: Option<&AttemptUsage> =
                if number == attempt { Some(&previewed) } else { run.attempt_usage(number) };
            entry.is_some_and(|usage| usage.unknown_reason.is_none())
        };
        let mut removals = Vec::new();
        for entry in entries(dir)? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if let Some(number) = out_attempt(&name) {
                // Only a real directory is descended into; a symlinked `out*` is never followed.
                let session = path.join("session");
                if entry.file_type()?.is_dir()
                    && (settled(number) || usage::export_readable(dir, number))
                    && fs::symlink_metadata(&session).is_ok_and(|meta| meta.is_dir())
                {
                    removals.push(Removal::Dir(session));
                }
            } else if state == State::Finished && entry.file_type()?.is_file() && is_stderr_log(&name) {
                removals.push(Removal::File(path));
            }
        }
        let brief = dir.join("brief.md");
        let input = dir.join("input.md");
        if run.brief != brief && regular(&brief) && regular(&input) && same_contents(&brief, &input) {
            removals.push(Removal::File(brief));
        }
        if removals.is_empty() {
            return Ok(());
        }
        for removal in removals {
            self.reclaim(removal)?;
        }
        self.report.runs_compacted += 1;
        Ok(())
    }

    /// Reclaim one planned path, counting its bytes; a dry run only counts.
    fn reclaim(&mut self, removal: Removal) -> Result<()> {
        let path = removal.path();
        let bytes = tree_bytes(path);
        if !self.options.dry_run {
            let removed =
                if matches!(removal, Removal::File(_)) { fs::remove_file(path) } else { fs::remove_dir_all(path) };
            removed.with_context(|| format!("remove {}", path.display()))?;
        }
        if matches!(removal, Removal::Session(_)) {
            self.report.sessions_pruned += 1;
        }
        self.report.bytes_reclaimed += bytes;
        Ok(())
    }

    /// Session ids the retained runs name. Vibe is the only executor with a session store here, so
    /// another executor's identity never enters the owner set. Owners are read after the candidate
    /// loop: a run published or resumed during the pass, and a Vibe run whose `session-id` file is
    /// not written yet but whose event stream already names the session, still protects its store.
    fn session_owners(&self) -> Result<BTreeMap<String, BTreeSet<String>>> {
        let mut owners: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for id in self.store.runs()?.into_iter().flatten() {
            if self.pruned.contains(&id.to_string()) {
                continue;
            }
            let dir = self.store.dir(&id);
            let sessions = match self.store.load(&id) {
                Ok(run) => run_sessions(&dir, &run),
                Err(_) => session_file(&dir).into_iter().collect(),
            };
            for session in sessions {
                owners.entry(session).or_default().insert(id.to_string());
            }
        }
        Ok(owners)
    }

    /// Session stores no retained run records, older than the age floor.
    fn sweep_sessions(&mut self) -> Result<()> {
        let sessions = self.store.root().join("vibe-sessions");
        let unified = sessions.join("unified");
        // A symlinked or non-directory parent is never descended into.
        if !fs::symlink_metadata(&unified).is_ok_and(|meta| meta.is_dir()) {
            return Ok(());
        }
        let owners = self.session_owners()?;
        let floor =
            if self.options.force { self.options.older_than } else { self.options.older_than.max(MIN_ORPHAN_AGE) };
        // One cutoff for the whole sweep: a store created after the ownership snapshot above must
        // not become eligible because the clock moved while the sweep ran.
        let now = SystemTime::now();
        for entry in entries(&unified)? {
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let Ok(name) = entry.file_name().into_string() else { continue };
            if !clean_component(&name) || session_locked(&sessions, &name) {
                continue;
            }
            let settled = fs::symlink_metadata(entry.path())
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|at| now.duration_since(at).ok())
                .is_some_and(|age| age >= floor);
            if !settled {
                continue;
            }
            let retained = owners.get(&name).is_some_and(|ids| ids.iter().any(|id| !self.pruned.contains(id)));
            if retained {
                continue;
            }
            self.reclaim(Removal::Session(entry.path()))?;
        }
        Ok(())
    }

    /// Dispatch receipts of pruned or vanished runs; retained runs keep theirs.
    fn prune_receipts(&mut self) -> Result<()> {
        let runs = self.store.root().join("runs");
        let floor =
            if self.options.force { self.options.older_than } else { self.options.older_than.max(MIN_ORPHAN_AGE) };
        let now = SystemTime::now();
        for entry in entries(&self.store.root().join("requests"))? {
            let path = entry.path();
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            let receipt = fs::read(&path).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
            let record = receipt.and_then(|receipt| receipt.get("run_id").and_then(Value::as_str).map(str::to_owned));
            let Some(record) = record.filter(|record| clean_component(record)) else {
                self.report.errors.push(format!("{}: unreadable request receipt", path.display()));
                continue;
            };
            if !self.pruned.contains(&record) {
                // A reservation still staging or published is not a vanished run.
                if present(&runs.join(format!(".{record}.pending")))? || present(&runs.join(&record))? {
                    continue;
                }
                // A vanished run's receipt waits out the orphan floor like every other orphan.
                let settled = fs::symlink_metadata(&path)
                    .and_then(|meta| meta.modified())
                    .ok()
                    .and_then(|at| now.duration_since(at).ok())
                    .is_some_and(|age| age >= floor);
                if !settled {
                    continue;
                }
            }
            self.reclaim(Removal::File(path))?;
            self.report.requests_pruned += 1;
        }
        Ok(())
    }
}

/// True when another process holds the lock at `dir/name`; creates nothing. `shared` probes as a
/// reader does, so it conflicts only with an exclusive holder; the exclusive probe conflicts with
/// any holder, reader or writer. A metadata error that is not absence counts as held, so an
/// unreadable lock never reads as free.
fn lock_held(dir: &Path, name: &str, shared: bool) -> bool {
    let path = dir.join(name);
    let Ok(file) = fs::File::open(&path) else {
        return !matches!(fs::symlink_metadata(&path), Err(error) if error.kind() == ErrorKind::NotFound);
    };
    if shared { file.try_lock_shared().is_err() } else { file.try_lock().is_err() }
}

/// Run ids named by protected writer slots or goal links; those runs are still in use. A record
/// that cannot be read or parsed fails the check instead of silently dropping its reference.
fn referenced_runs(store: &Store) -> Result<BTreeSet<String>> {
    let mut referenced = BTreeSet::new();
    for entry in entries(&store.root().join("writers"))? {
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == "owner") {
            let owner = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
            referenced.insert(owner.trim().to_owned());
        }
    }
    for entry in entries(&store.root().join("work"))? {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let bytes = fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let record: Value = serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
        if let Some(run_id) = record.pointer("/assignment/link/run_id").and_then(Value::as_str) {
            referenced.insert(run_id.to_owned());
        }
    }
    Ok(referenced)
}

/// Session ids one run directory names for Vibe session-store ownership.
fn run_sessions(dir: &Path, run: &Run) -> Vec<String> {
    if run.launch.target().executor() != Executor::Vibe {
        return Vec::new();
    }
    let recorded = match &run.launch {
        Launch::Launched { native: Native::Script(ScriptNative::Vibe { session_id, .. }), .. } => {
            Some(session_id.clone())
        }
        Launch::PendingResume { previous: Native::Script(ScriptNative::Vibe { session_id, .. }), .. } => {
            Some(session_id.clone())
        }
        _ => None,
    };
    // An unconfirmed Vibe launch has not written `session-id` yet; its opening event names the session.
    let opening = recorded.is_none().then(|| opening_session(dir, run)).flatten();
    recorded.into_iter().chain(session_file(dir)).chain(opening).filter(|session| clean_component(session)).collect()
}

/// The `sessionId` on the first line of the current attempt's event stream.
fn opening_session(dir: &Path, run: &Run) -> Option<String> {
    let file = fs::File::open(dir.join(run.launch_events_name())).ok()?;
    let mut line = String::new();
    BufReader::new(file).read_line(&mut line).ok()?;
    let event: Value = serde_json::from_str(line.trim()).ok()?;
    event.get("sessionId")?.as_str().map(str::to_owned)
}

fn session_file(dir: &Path) -> Option<String> {
    let session = fs::read_to_string(dir.join("session-id")).ok()?;
    let session = session.trim().to_owned();
    clean_component(&session).then_some(session)
}

/// True when a live executor holds `vibe-sessions/active/<session>.lock`.
fn session_locked(sessions: &Path, session: &str) -> bool {
    lock_held(&sessions.join("active"), &format!("{session}.lock"), true)
}

/// Attempt number of an `out<suffix>` directory; plain `out` is attempt 1.
fn out_attempt(name: &str) -> Option<NonZeroU32> {
    let suffix = name.strip_prefix("out")?;
    if suffix.is_empty() {
        return NonZeroU32::new(1);
    }
    suffix.parse().ok()
}

fn is_stderr_log(name: &str) -> bool {
    name.starts_with("stderr") && name.ends_with(".log")
}

/// Session and run ids are ASCII alphanumeric with dashes: never `.vibe-meta-*.lock`.
fn clean_component(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

/// True for a regular file that is not a symlink.
fn regular(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file())
}

/// True when both files are readable and hold identical bytes.
fn same_contents(left: &Path, right: &Path) -> bool {
    match (fs::read(left), fs::read(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
    }
}

/// True when `path` is present; a metadata error other than absence is an error, not absence.
fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

fn entries(dir: &Path) -> Result<Vec<fs::DirEntry>> {
    let mut items = Vec::new();
    match fs::read_dir(dir) {
        Ok(read) => {
            for entry in read {
                items.push(entry?);
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| format!("read {}", dir.display())),
    }
    Ok(items)
}

/// Bytes a removal reclaims; a symlink counts as its own length, never its target.
fn tree_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else { return 0 };
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path).map(|read| read.flatten().map(|entry| tree_bytes(&entry.path())).sum()).unwrap_or(0)
}

fn unix_now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

/// Parse an RFC 3339 timestamp such as `run.created_at`.
fn unix_seconds(stamp: &str) -> Option<u64> {
    let parsed = time::OffsetDateTime::parse(stamp, &time::format_description::well_known::Rfc3339).ok()?;
    u64::try_from(parsed.unix_timestamp()).ok()
}
