//! `herder gc`: reclaim disk space from settled runs and orphan session stores.
//!
//! Compaction removes only artifacts nothing reads back: session checkpoints whose export or
//! settled usage supersedes them, stderr logs, a script copy of the brief when `input.md` holds
//! the same bytes, and unreferenced Vibe session stores. Everything else in a run directory
//! stays, so `status`, `resume --request-id` and usage accounting keep working.

use crate::{
    claude,
    domain::{Executor, Launch, Native, Run, ScriptNative, State},
    store::{RunId, Store},
};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    num::NonZeroU32,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

/// Launch gate window: a session store younger than this may belong to a worker whose
/// `session-id` is not recorded yet.
const MIN_ORPHAN_AGE: Duration = Duration::from_secs(300);

pub(crate) struct Options {
    pub older_than: Duration,
    pub keep: usize,
    pub prune_runs: bool,
    pub dry_run: bool,
    pub force: bool,
}

#[derive(Serialize)]
struct Report {
    dry_run: bool,
    prune_runs: bool,
    runs_compacted: usize,
    runs_pruned: usize,
    sessions_pruned: usize,
    requests_pruned: usize,
    skipped_live: usize,
    skipped_worktree: usize,
    skipped_referenced: usize,
    bytes_reclaimed: u64,
    errors: Vec<String>,
}

/// One planned removal. `session` marks a `vibe-sessions/unified/<id>` store, which the
/// report counts separately from checkpoint and log deletions inside a run directory.
struct Removal {
    path: PathBuf,
    dir: bool,
    session: bool,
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

/// Run one pass, print the stable `{ok, data, error}` envelope and exit with its code.
pub(crate) fn handle(store: &Store, options: Options, json_output: bool) -> ! {
    let (report, error) = match run(store, &options) {
        Ok(report) => (Some(report), None),
        Err(error) => (None, Some(format!("{error:#}"))),
    };
    let failed = error.is_some() || report.as_ref().is_some_and(|report| !report.errors.is_empty());
    let code = i32::from(failed);
    if json_output {
        println!("{}", serde_json::json!({"ok": !failed, "data": report, "error": error}));
    } else if let Some(report) = &report {
        print_human(report);
        for failure in &report.errors {
            eprintln!("gc: {failure}");
        }
    } else if let Some(error) = &error {
        eprintln!("{error}");
    }
    std::process::exit(code)
}

fn print_human(report: &Report) {
    if report.dry_run {
        println!("dry run: nothing deleted");
    }
    println!("runs compacted: {}", report.runs_compacted);
    println!("runs pruned: {}", report.runs_pruned);
    println!("sessions pruned: {}", report.sessions_pruned);
    println!("requests pruned: {}", report.requests_pruned);
    println!("bytes reclaimed: {}", report.bytes_reclaimed);
    println!(
        "skipped: {} live, {} worktree, {} referenced",
        report.skipped_live, report.skipped_worktree, report.skipped_referenced
    );
}

struct Gc<'a> {
    store: &'a Store,
    options: &'a Options,
    /// Run ids a protected writer slot or a goal link still names.
    referenced: BTreeSet<String>,
    /// Session ids each stored run names, from its `session-id` file and `run.json`.
    owners: BTreeMap<String, BTreeSet<String>>,
    /// Run ids this pass prunes, or would prune on a dry run.
    pruned: BTreeSet<String>,
    report: Report,
}

fn run(store: &Store, options: &Options) -> Result<Report> {
    let mut gc = Gc {
        store,
        options,
        referenced: referenced_runs(store)?,
        owners: session_owners(store)?,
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
        // Lifecycle lock first, then run.lock; declaration order makes run.lock drop first.
        let _lifecycle = match self.store.load(id)?.launch.target().executor() == Executor::Claude && !dry {
            true => match claude::try_lock_lifecycle(&dir)? {
                Some(lock) => Some(lock),
                None => return self.gate(Gate::Live),
            },
            false => None,
        };
        if dry && lock_held(&dir, "claude-worker.lock") {
            return self.gate(Gate::Live);
        }
        let locked = if dry && lock_held(&dir, "run.lock") {
            return self.gate(Gate::Live);
        } else if dry {
            None
        } else {
            match self.store.try_lock(id)? {
                Some(locked) => Some(locked),
                None => return self.gate(Gate::Live),
            }
        };
        let mut run = match &locked {
            Some(locked) => locked.load()?,
            None => self.store.load(id)?,
        };
        let state = match &locked {
            Some(locked) => crate::runs::observe(&mut run, Some(locked)).state(),
            // A dry run never writes `run.json`, so it observes a read-only snapshot.
            None => {
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                crate::runs::observe_snapshot(&mut run, &dir, deadline).state()
            }
        };
        if matches!(state, State::Running | State::Blocked) {
            return self.gate(Gate::Live);
        }
        let settled = matches!(state, State::Finished | State::Failed | State::Stopped)
            && matches!(run.launch, Launch::Launched { .. } | Launch::Failed { .. });
        if !settled && !self.options.force {
            return self.gate(Gate::Live);
        }
        let worktree =
            run.worktree.as_ref().is_some_and(|worktree| worktree.active || worktree.claude_trust_file.is_some());
        if worktree && !self.options.force {
            return self.gate(Gate::Worktree);
        }
        if self.referenced.contains(&run.id) && !self.options.force {
            return self.gate(Gate::Referenced);
        }
        if self.options.prune_runs { self.prune(&dir, &run) } else { self.compact(&dir, &run) }
    }

    /// Count a skipped candidate.
    fn gate(&mut self, gate: Gate) -> Result<()> {
        match gate {
            Gate::Live => self.report.skipped_live += 1,
            Gate::Worktree => self.report.skipped_worktree += 1,
            Gate::Referenced => self.report.skipped_referenced += 1,
        }
        Ok(())
    }

    fn prune(&mut self, dir: &Path, run: &Run) -> Result<()> {
        let removal = Removal { path: dir.to_owned(), dir: true, session: false };
        self.reclaim(removal)?;
        self.report.runs_pruned += 1;
        self.pruned.insert(run.id.clone());
        Ok(())
    }

    fn compact(&mut self, dir: &Path, run: &Run) -> Result<()> {
        // A run whose current attempt has no usage entry still owes extraction its evidence.
        if run.attempt_usage(run.launch_attempt()).is_none() {
            return Ok(());
        }
        let file = |path: PathBuf| Removal { path, dir: false, session: false };
        let mut removals = Vec::new();
        for entry in entries(dir)? {
            let name = entry.file_name().to_string_lossy().into_owned();
            let path = entry.path();
            if let Some(attempt) = out_attempt(&name) {
                if session_unneeded(run, &path, attempt) {
                    removals.push(Removal { path: path.join("session"), dir: true, session: false });
                }
            } else if entry.file_type()?.is_file() && is_stderr_log(&name) {
                removals.push(file(path));
            }
        }
        let regular = |name: &str| fs::symlink_metadata(dir.join(name)).is_ok_and(|meta| meta.is_file());
        if regular("brief.md") && regular("input.md") {
            removals.push(file(dir.join("brief.md")));
        }
        removals.extend(self.owned_session(run, dir).map(|path| Removal { path, dir: true, session: true }));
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
        let bytes = tree_bytes(&removal.path);
        if !self.options.dry_run {
            let removed = if removal.dir { fs::remove_dir_all(&removal.path) } else { fs::remove_file(&removal.path) };
            removed.with_context(|| format!("remove {}", removal.path.display()))?;
        }
        if removal.session {
            self.report.sessions_pruned += 1;
        }
        self.report.bytes_reclaimed += bytes;
        Ok(())
    }

    /// The run's `vibe-sessions/unified/<session-id>` when no retained run still owns it.
    fn owned_session(&self, run: &Run, dir: &Path) -> Option<PathBuf> {
        let sessions = self.store.root().join("vibe-sessions");
        let saved = fs::read_to_string(dir.join("vibe-session-save-dir")).ok()?;
        if Path::new(saved.trim()).canonicalize().ok()? != sessions.canonicalize().ok()? {
            return None;
        }
        run_sessions(dir, run).into_iter().find_map(|session| {
            let shared = self
                .owners
                .get(&session)
                .is_some_and(|owners| owners.iter().any(|owner| owner != &run.id && !self.pruned.contains(owner)));
            self.session_store(&sessions, &session, shared)
        })
    }

    /// A session store that is a real, unlocked directory; never a dotfile or symlink.
    fn session_store(&self, sessions: &Path, session: &str, shared: bool) -> Option<PathBuf> {
        if shared || !clean_component(session) {
            return None;
        }
        let path = sessions.join("unified").join(session);
        let real = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
        (real && !session_locked(sessions, session)).then_some(path)
    }

    /// Session stores no retained run records, older than the launch gate floor.
    fn sweep_sessions(&mut self) -> Result<()> {
        let sessions = self.store.root().join("vibe-sessions");
        let floor =
            if self.options.force { self.options.older_than } else { self.options.older_than.max(MIN_ORPHAN_AGE) };
        for entry in entries(&sessions.join("unified"))? {
            let Ok(name) = entry.file_name().into_string() else { continue };
            let Ok(meta) = fs::symlink_metadata(entry.path()) else { continue };
            let settled = meta
                .modified()
                .ok()
                .and_then(|at| SystemTime::now().duration_since(at).ok())
                .is_some_and(|age| age >= floor);
            if !meta.is_dir() || !clean_component(&name) || !settled {
                continue;
            }
            let referenced =
                self.owners.get(&name).is_some_and(|owners| owners.iter().any(|owner| !self.pruned.contains(owner)));
            if referenced {
                continue;
            }
            let Some(path) = self.session_store(&sessions, &name, false) else { continue };
            self.reclaim(Removal { path, dir: true, session: true })?;
        }
        Ok(())
    }

    /// Dispatch receipts of pruned or vanished runs; retained runs keep theirs.
    fn prune_receipts(&mut self) -> Result<()> {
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
            if !self.pruned.contains(&record) && self.store.root().join("runs").join(&record).is_dir() {
                continue;
            }
            self.reclaim(Removal { path, dir: false, session: false })?;
            self.report.requests_pruned += 1;
        }
        Ok(())
    }
}

/// True when another process holds the lock file at `dir/name`; creates nothing.
fn lock_held(dir: &Path, name: &str) -> bool {
    let Ok(file) = fs::File::open(dir.join(name)) else { return false };
    file.try_lock_shared().is_err()
}

/// Run ids named by protected writer slots or goal links; those runs are still in use.
fn referenced_runs(store: &Store) -> Result<BTreeSet<String>> {
    let mut referenced = BTreeSet::new();
    for entry in entries(&store.root().join("writers"))? {
        let path = entry.path();
        if path.extension().is_some_and(|extension| extension == "owner")
            && let Ok(owner) = fs::read_to_string(&path)
        {
            referenced.insert(owner.trim().to_owned());
        }
    }
    for entry in entries(&store.root().join("work"))? {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let link = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
            .and_then(|record| record.pointer("/assignment/link/run_id").and_then(Value::as_str).map(str::to_owned));
        referenced.extend(link);
    }
    Ok(referenced)
}

/// Session ids each stored run names, from its `session-id` file and `run.json`.
fn session_owners(store: &Store) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let mut owners: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for id in store.runs()?.into_iter().flatten() {
        let dir = store.dir(&id);
        let run = store.load(&id).ok();
        let sessions = match &run {
            Some(run) => run_sessions(&dir, run),
            None => session_file(&dir).into_iter().collect(),
        };
        for session in sessions {
            owners.entry(session).or_default().insert(id.to_string());
        }
    }
    Ok(owners)
}

/// The session ids one run directory names.
fn run_sessions(dir: &Path, run: &Run) -> Vec<String> {
    let natives = match &run.launch {
        Launch::Launched { native, .. } => [Some(native)],
        Launch::PendingResume { previous, .. } => [Some(previous)],
        _ => [None],
    };
    let native = natives
        .into_iter()
        .flatten()
        .map(|native| match native {
            Native::Claude(native) => native.session_id.clone(),
            Native::Script(ScriptNative::Vibe { session_id, .. }) => session_id.clone(),
            Native::Script(ScriptNative::Codex { thread_id, .. }) => thread_id.clone(),
            Native::Script(ScriptNative::Agy { conversation_id, .. }) => conversation_id.clone(),
        })
        .filter(|session| clean_component(session));
    native.chain(session_file(dir)).collect()
}

fn session_file(dir: &Path) -> Option<String> {
    let session = fs::read_to_string(dir.join("session-id")).ok()?;
    let session = session.trim().to_owned();
    clean_component(&session).then_some(session)
}

/// True when a live executor holds `vibe-sessions/active/<session>.lock`.
fn session_locked(sessions: &Path, session: &str) -> bool {
    let path = sessions.join("active").join(format!("{session}.lock"));
    let Ok(file) = fs::File::open(&path) else {
        return !matches!(fs::symlink_metadata(&path), Err(error) if error.kind() == ErrorKind::NotFound);
    };
    file.try_lock_shared().is_err()
}

/// `out*/session` is only a fallback for missing export evidence, never the sole record.
fn session_unneeded(run: &Run, out: &Path, attempt: NonZeroU32) -> bool {
    let dir = |path: PathBuf| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
    let file = |path: PathBuf| fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file());
    dir(out.join("session"))
        && (file(out.join("export.json"))
            || run.attempt_usage(attempt).is_some_and(|usage| usage.unknown_reason.is_none()))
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
