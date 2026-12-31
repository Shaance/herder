//! Best-effort per-attempt usage extraction from executor artifacts, run only from writable
//! observations of a terminal state with a settled launch identity. Parsers read only
//! empirically verified shapes and fail closed (`unknown_reason`) instead of guessing.

use crate::{
    domain::{AttemptUsage, Executor, Launch, Native, Run, ScriptNative, State},
    process,
    runs::ObservationStore,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    fs,
    io::BufRead,
    num::NonZeroU32,
    path::{Path, PathBuf},
};

/// Record the settled attempt's usage unless final; best-effort, never altering the observation.
pub fn maybe_record(run: &mut Run, dir: &Path, state: State, store: &ObservationStore) {
    // Read-only snapshots (work show) never record usage, in memory or on disk.
    if !matches!(store, ObservationStore::Write(_)) {
        return;
    }
    let Some(Route::Extract(attempt)) = settle(run, state) else {
        return;
    };
    let usage = extract(run, attempt, dir);
    if run.attempt_usage(attempt) == Some(&usage) {
        return;
    }
    run.upsert_attempt_usage(usage);
    if let ObservationStore::Write(locked) = store {
        let _ = locked.save(run);
    }
}

/// Read-only preview of the usage `maybe_record` would record for a settled attempt: it returns
/// the same entry without writing `run.json`, so a dry run computes the same eligibility as a
/// real pass. None when the attempt is unsettled, its entry is already final, or the run cannot
/// yield usage at all.
pub fn preview(run: &Run, dir: &Path, state: State) -> Option<AttemptUsage> {
    match settle(run, state)? {
        Route::Existing(existing) => Some(existing),
        Route::Extract(attempt) => Some(extract(run, attempt, dir)),
    }
}

/// What a settled observation may do with an attempt's usage entry.
enum Route {
    /// Recorded and final: nothing to write, and a preview repeats it as it stands.
    Existing(AttemptUsage),
    /// Absent, partial or the Claude transcript tier, which may upgrade in place.
    Extract(NonZeroU32),
}

fn settle(run: &Run, state: State) -> Option<Route> {
    if !matches!(state, State::Finished | State::Failed | State::Stopped) {
        return None;
    }
    if matches!(run.launch, Launch::Starting { .. } | Launch::Accepted { .. } | Launch::PendingResume { .. }) {
        return None;
    }
    let attempt = run.launch_attempt();
    match run.attempt_usage(attempt) {
        Some(existing) if existing.unknown_reason.is_none() && existing.source != "claude_transcript" => {
            Some(Route::Existing(existing.clone()))
        }
        _ => Some(Route::Extract(attempt)),
    }
}

/// True when the attempt's `out<N>/export.json` parses as JSON, so extraction reads it instead of
/// falling back to the session checkpoint. An empty or corrupt file is not export evidence.
pub fn export_readable(dir: &Path, attempt: NonZeroU32) -> bool {
    let suffix = if attempt.get() == 1 { String::new() } else { attempt.to_string() };
    read_json(&dir.join(format!("out{suffix}/export.json"))).is_some()
}

fn extract(run: &Run, attempt: NonZeroU32, dir: &Path) -> AttemptUsage {
    let (executor, native) = match &run.launch {
        Launch::Launched { native, .. } => (native.target().executor(), Some(native)),
        Launch::Failed { target, .. } => (target.executor(), None),
        _ => unreachable!("maybe_record skips unsettled launches"),
    };
    let ctx = Ctx {
        attempt,
        suffix: if attempt.get() == 1 { String::new() } else { attempt.to_string() },
        dir,
        // `attempt_usage` is sorted by attempt, so this attempt's predecessors are its prefix.
        prior: &run.attempt_usage[..run.attempt_usage.partition_point(|usage| usage.attempt < attempt)],
        created_at: &run.created_at,
    };
    match executor {
        Executor::Vibe => vibe(&ctx, native),
        Executor::Codex => {
            let home =
                std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| process::home().join(".codex"));
            codex(&ctx, native, &home)
        }
        Executor::Claude => claude(&ctx, native),
        Executor::Agy => agy(&ctx),
    }
}

struct Ctx<'a> {
    attempt: NonZeroU32,
    suffix: String,
    dir: &'a Path,
    prior: &'a [AttemptUsage],
    created_at: &'a str,
}

impl Ctx<'_> {
    fn base(&self, source: &str) -> AttemptUsage {
        AttemptUsage {
            attempt: self.attempt,
            effective_model: None,
            input_tokens: None,
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cost_usd: None,
            source: source.to_owned(),
            unknown_reason: None,
        }
    }

    fn unavailable(&self, reason: &str) -> AttemptUsage {
        AttemptUsage { unknown_reason: Some(reason.to_owned()), ..self.base("unavailable") }
    }

    fn complete_prior(&self, number: u32) -> Option<&AttemptUsage> {
        self.prior.iter().find(|usage| usage.attempt.get() == number && usage.unknown_reason.is_none())
    }

    /// Per-attempt delta from a cumulative total: attempt 1 keeps it, later attempts subtract
    /// prior recorded totals; Err names the fail-closed reason.
    fn delta(&self, cumulative: Totals) -> Result<Totals, &'static str> {
        if !cumulative.invariant_ok() {
            return Err("inconsistent_usage_totals");
        }
        if self.attempt.get() == 1 {
            return Ok(cumulative);
        }
        let mut baseline = Totals::default();
        for number in 1..self.attempt.get() {
            let prior = self.complete_prior(number).ok_or("missing_prior_attempt_baseline")?;
            let recorded = Totals {
                input: prior.input_tokens.ok_or("missing_prior_attempt_baseline")?,
                output: prior.output_tokens.ok_or("missing_prior_attempt_baseline")?,
                cache_read: prior.cache_read_tokens.ok_or("missing_prior_attempt_baseline")?,
                // Vibe reports no cache-write counter, so a finished export attempt records none
                // and is still an exact baseline for a later cumulative meta total.
                cache_write: match prior.cache_write_tokens {
                    Some(cache_write) => cache_write,
                    None if prior.source == "vibe_export" => 0,
                    None => return Err("missing_prior_attempt_baseline"),
                },
            };
            baseline = baseline.checked_add(recorded).ok_or("inconsistent_usage_totals")?;
        }
        let delta = cumulative.checked_sub(baseline).ok_or("missing_prior_attempt_baseline")?;
        if !delta.invariant_ok() {
            return Err("inconsistent_usage_totals");
        }
        Ok(delta)
    }

    /// Per-attempt cost delta from a cumulative session cost; None when a prior attempt is
    /// unrecorded, partial or costless, or the cumulative cost moved backwards.
    fn delta_cost(&self, cumulative: Option<f64>) -> Option<f64> {
        let cumulative = clean_cost(cumulative)?;
        if self.attempt.get() == 1 {
            return Some(cumulative);
        }
        let prior_sum =
            (1..self.attempt.get()).try_fold(0.0, |sum, number| Some(sum + self.complete_prior(number)?.cost_usd?))?;
        // Tolerate floating-point rounding only; a real decrease fails closed.
        if cumulative < prior_sum - 1e-9 {
            return None;
        }
        clean_cost(Some((cumulative - prior_sum).max(0.0)))
    }
}

/// Token totals with the shared invariant: input is TOTAL input (cache reads and writes included).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Totals {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
}

impl Totals {
    fn checked_add(self, other: Totals) -> Option<Totals> {
        Some(Totals {
            input: self.input.checked_add(other.input)?,
            output: self.output.checked_add(other.output)?,
            cache_read: self.cache_read.checked_add(other.cache_read)?,
            cache_write: self.cache_write.checked_add(other.cache_write)?,
        })
    }

    fn checked_sub(self, other: Totals) -> Option<Totals> {
        Some(Totals {
            input: self.input.checked_sub(other.input)?,
            output: self.output.checked_sub(other.output)?,
            cache_read: self.cache_read.checked_sub(other.cache_read)?,
            cache_write: self.cache_write.checked_sub(other.cache_write)?,
        })
    }

    fn invariant_ok(self) -> bool {
        self.cache_read.checked_add(self.cache_write).is_some_and(|cached| cached <= self.input)
    }

    fn apply(self, usage: &mut AttemptUsage) {
        usage.input_tokens = Some(self.input);
        usage.output_tokens = Some(self.output);
        usage.cache_read_tokens = Some(self.cache_read);
        usage.cache_write_tokens = Some(self.cache_write);
    }
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

/// Call `f` for each well-formed JSON line. An absent file is fine; a corrupt line fails the
/// whole stream closed, naming one reason for every caller. A corrupt line does not stop the
/// scan: the well-formed records after it are still reported to `f`, so a stream with a bad line
/// keeps whatever its clean records prove.
fn for_each_jsonl(path: &Path, mut f: impl FnMut(Value)) -> Result<(), &'static str> {
    const MALFORMED: &str = "malformed_usage_stream";
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(_) => return Err(MALFORMED),
    };
    let mut corrupt = false;
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else { return Err(MALFORMED) };
        match serde_json::from_str(line.trim()) {
            Ok(value) => f(value),
            Err(_) if line.trim().is_empty() => {}
            Err(_) => corrupt = true,
        }
    }
    if corrupt { Err(MALFORMED) } else { Ok(()) }
}

fn clean_cost(cost: Option<f64>) -> Option<f64> {
    cost.filter(|cost| cost.is_finite() && *cost >= 0.0)
}

fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer)?.as_str()
}

fn req_u64(value: &Value, key: &str) -> Option<u64> {
    value.get(key)?.as_u64()
}

fn opt_u64(value: &Value, key: &str) -> Option<u64> {
    match value.get(key) {
        None | Some(Value::Null) => Some(0),
        Some(value) => value.as_u64(),
    }
}

/// Fail closed when cache counters exceed total input (or overflow): clear tokens and name the reason.
fn enforce_invariant(usage: &mut AttemptUsage) -> Option<&'static str> {
    let cached = usage.cache_read_tokens.unwrap_or(0).checked_add(usage.cache_write_tokens.unwrap_or(0));
    if let Some(input) = usage.input_tokens
        && cached.is_none_or(|cached| cached > input)
    {
        usage.input_tokens = None;
        usage.output_tokens = None;
        usage.cache_read_tokens = None;
        usage.cache_write_tokens = None;
        return Some("inconsistent_usage_totals");
    }
    None
}

fn vibe(ctx: &Ctx, native: Option<&Native>) -> AttemptUsage {
    let export = ctx.dir.join(format!("out{}/export.json", ctx.suffix));
    let session_id = match native {
        Some(Native::Script(ScriptNative::Vibe { session_id, .. })) => valid_session_id(session_id),
        _ => None,
    };
    if let Some(json) = read_json(&export) {
        let mut usage = ctx.base("vibe_export");
        let usage_null = json.get("usage").is_none_or(Value::is_null);
        if let Some(reported) = json.get("usage").filter(|usage| !usage.is_null()) {
            usage.input_tokens = reported.get("input_tokens").and_then(Value::as_u64);
            usage.output_tokens = reported.get("output_tokens").and_then(Value::as_u64);
            usage.cache_read_tokens = reported.get("cached_input_tokens").and_then(Value::as_u64);
        }
        usage.cost_usd = clean_cost(json.get("cost_usd").and_then(Value::as_f64));
        usage.effective_model = export_model(&json);
        let subagents = json.get("subagents").and_then(Value::as_array).is_some_and(|entries| !entries.is_empty());
        // A stopped/terminated export writes `"usage": null`; recover the attempt's tokens from the
        // Vibe unified session store. A pre-turn failure (usage_error/config_error) never ran a
        // turn, so it never pulls the session's tokens, and its `effective_model` stays recorded.
        let pre_turn_error =
            matches!(json.get("outcome").and_then(Value::as_str), Some("usage_error" | "config_error"));
        if usage_null
            && !pre_turn_error
            && let Some(store) = session_id.and_then(|id| unified_store(ctx, id))
        {
            let model = usage.effective_model.clone().or_else(|| store.model());
            let clean_stop = json.get("outcome").and_then(Value::as_str) == Some("terminated");
            let subagents = subagents || store.has_children();
            return unified_entry(ctx, unified_totals(ctx, &store), model, subagents, clean_stop).unwrap_or_else(
                || {
                    usage.unknown_reason = Some("export_usage_null".into());
                    usage
                },
            );
        }
        if let Some(reason) = enforce_invariant(&mut usage) {
            usage.unknown_reason = Some(reason.into());
        } else if usage.input_tokens.is_none() || usage.output_tokens.is_none() {
            usage.unknown_reason = Some("export_usage_null".into());
        } else if subagents {
            // Subagent usage is reported per child over its whole life; root counters exclude it.
            usage.unknown_reason = Some("excludes_subagent_usage".into());
        }
        return usage;
    }
    // Export missing (hard kill before Vibe flushed it): recover from the unified session store,
    // then from the legacy session checkpoint.
    if let Some(store) = session_id.and_then(|id| unified_store(ctx, id)) {
        let model = store.model();
        let subagents = store.has_children();
        if let Some(usage) = unified_entry(ctx, unified_totals(ctx, &store), model, subagents, false) {
            return usage;
        }
    }
    // Hard kill before export: recover partial tokens from the session checkpoint.
    if let Some(committed) = vibe_checkpoint(ctx) {
        let mut usage = ctx.base("vibe_checkpoint");
        usage.input_tokens = committed.get("input_tokens").and_then(Value::as_u64);
        usage.output_tokens = committed.get("output_tokens").and_then(Value::as_u64);
        usage.cache_read_tokens = committed.get("cached_input_tokens").and_then(Value::as_u64);
        usage.unknown_reason = Some("partial_checkpoint_only".into());
        if let Some(reason) = enforce_invariant(&mut usage) {
            usage.unknown_reason = Some(reason.into());
        }
        return usage;
    }
    ctx.unavailable("missing_export_json")
}

/// The canonical upstream model id from `export.json`, falling back to the Vibe alias; never run.model.
fn export_model(json: &Value) -> Option<String> {
    let config = json.get("config").filter(|config| !config.is_null())?;
    let active = config.get("active_model").and_then(Value::as_str);
    active.and_then(|alias| config.get("models")?.get(alias)?.get("name")?.as_str()).or(active).map(str::to_owned)
}

/// Vibe unified sessions are addressed by session id as a single path-segment file name; reject
/// separators and `..` outright instead of joining them into a path.
fn valid_session_id(session_id: &str) -> Option<&str> {
    (!session_id.is_empty()
        && session_id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then_some(session_id)
}

/// The Vibe unified session store for one session: its `meta.json` and its `target/session.events.*.jsonl`
/// files. None when the run predates the unified layout (no meta and no event files), so the legacy
/// `out{suffix}/session/` checkpoint still answers.
struct UnifiedStore {
    events: Vec<PathBuf>,
    meta: Option<Value>,
}

impl UnifiedStore {
    fn model(&self) -> Option<String> {
        let config = self.meta.as_ref()?.get("config")?;
        config
            .get("model_name")
            .and_then(Value::as_str)
            .or_else(|| config.get("active_model").and_then(Value::as_str))
            .map(str::to_owned)
    }

    fn has_children(&self) -> bool {
        self.meta
            .as_ref()
            .and_then(|meta| meta.get("child_sessions"))
            .and_then(Value::as_array)
            .is_some_and(|children| !children.is_empty())
    }
}

fn unified_store(ctx: &Ctx, session_id: &str) -> Option<UnifiedStore> {
    let save_dir = fs::read_to_string(ctx.dir.join("vibe-session-save-dir")).ok()?;
    let save_dir = save_dir.trim();
    if save_dir.is_empty() {
        return None;
    }
    let dir = Path::new(save_dir).join("unified").join(session_id);
    if !dir.is_dir() {
        return None;
    }
    let events = session_event_files(&dir.join("target"))?;
    let meta = read_json(&dir.join("meta.json"));
    if meta.is_none() && events.is_empty() {
        return None;
    }
    Some(UnifiedStore { events, meta })
}

/// `target/session.events.<N>.jsonl` files, sorted numerically by `<N>` so `.10.jsonl` follows
/// `.9.jsonl`. A missing `target/` directory only means no event files were written yet; any
/// other read error fails the store instead of silently dropping events.
fn session_event_files(target: &Path) -> Option<Vec<PathBuf>> {
    let entries = match fs::read_dir(target) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Some(Vec::new()),
        Err(_) => return None,
    };
    let mut events: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("session.events.") && name.ends_with(".jsonl"))
        })
        .collect();
    events.sort_by_key(|path| event_file_order(path));
    Some(events)
}

/// Sort key for a `session.events.<N>.jsonl` file: its parsed `<N>`, or the file name (after every
/// numbered file) when the number does not parse.
fn event_file_order(path: &Path) -> (u64, Option<String>) {
    let name = path.file_name().and_then(|name| name.to_str()).unwrap_or_default();
    let number = name
        .strip_prefix("session.events.")
        .and_then(|rest| rest.strip_suffix(".jsonl"))
        .and_then(|digits| digits.parse::<u64>().ok());
    match number {
        Some(number) => (number, None),
        None => (u64::MAX, Some(name.to_owned())),
    }
}

enum UnifiedOutcome {
    Tokens {
        totals: Totals,
        source: &'static str,
    },
    /// Neither a matching turn event nor a meta `token_usage` is available.
    Missing,
    /// Deterministic malformed, inconsistent or baseline-free evidence: fail closed, naming the
    /// source tier that was being read.
    Broken {
        source: &'static str,
        reason: &'static str,
    },
}

/// The attempt's per-turn usage from the unified store: the last `session_usage_updated` event whose
/// `payload.turn.id` matches the attempt's own `turnId`, else `meta.json`'s session-cumulative
/// `token_usage` passed through `ctx.delta`.
fn unified_totals(ctx: &Ctx, store: &UnifiedStore) -> UnifiedOutcome {
    const EVENTS: &str = "vibe_session_events";
    const META: &str = "vibe_session_meta";
    let turn_id = match attempt_turn_id(ctx) {
        Ok(turn_id) => turn_id,
        Err(reason) => return UnifiedOutcome::Broken { source: EVENTS, reason },
    };
    if let Some(turn_id) = turn_id {
        match turn_usage(&store.events, &turn_id) {
            Err(reason) => return UnifiedOutcome::Broken { source: EVENTS, reason },
            Ok(Some((input, output, cache_read))) => {
                let totals = Totals { input, output, cache_read, cache_write: 0 };
                return if totals.invariant_ok() {
                    UnifiedOutcome::Tokens { totals, source: EVENTS }
                } else {
                    UnifiedOutcome::Broken { source: EVENTS, reason: "inconsistent_usage_totals" }
                };
            }
            // No matching event: fall through to the meta cumulative delta.
            Ok(None) => {}
        }
    }
    // `meta.json` is session-cumulative across resumes, so attempt > 1 must subtract prior
    // attempts' recorded totals and fails closed without a clean baseline.
    let Some(meta_usage) =
        store.meta.as_ref().and_then(|meta| meta.get("token_usage")).filter(|usage| !usage.is_null())
    else {
        return UnifiedOutcome::Missing;
    };
    let Some(input) = req_u64(meta_usage, "input_tokens") else {
        return UnifiedOutcome::Broken { source: META, reason: "malformed_usage_stream" };
    };
    let Some(output) = req_u64(meta_usage, "output_tokens") else {
        return UnifiedOutcome::Broken { source: META, reason: "malformed_usage_stream" };
    };
    let Some(cache_read) = opt_u64(meta_usage, "cached_input_tokens") else {
        return UnifiedOutcome::Broken { source: META, reason: "malformed_usage_stream" };
    };
    let totals = Totals { input, output, cache_read, cache_write: 0 };
    if !totals.invariant_ok() {
        return UnifiedOutcome::Broken { source: META, reason: "inconsistent_usage_totals" };
    }
    match ctx.delta(totals) {
        Ok(delta) if ctx.attempt.get() > 1 && delta.input == 0 && delta.output == 0 => {
            // Cumulative equals the prior baseline: the resumed attempt died before any new
            // token was counted, so it fails closed as missing rather than reporting zero tokens.
            UnifiedOutcome::Missing
        }
        Ok(delta) => UnifiedOutcome::Tokens { totals: delta, source: META },
        Err(reason) => UnifiedOutcome::Broken { source: META, reason },
    }
}

/// The attempt's turn id from its own streaming `events{suffix}.jsonl` (the last one seen); a
/// stream that reads corrupt fails closed instead of answering an earlier turn.
fn attempt_turn_id(ctx: &Ctx) -> Result<Option<String>, &'static str> {
    let path = ctx.dir.join(format!("events{}.jsonl", ctx.suffix));
    let mut turn_id = None;
    for_each_jsonl(&path, |event| {
        if let Some(id) = text(&event, "/turnId").filter(|id| !id.is_empty()) {
            turn_id = Some(id.to_owned());
        }
    })?;
    Ok(turn_id)
}

/// The last `session_usage_updated` event for `turn_id` across the unified session event files, as
/// `(inputTokens, outputTokens, cachedInputTokens)`; Err on unreadable, corrupt or malformed
/// evidence. A non-clean read never answers counts from a partial prefix.
fn turn_usage(events: &[PathBuf], turn_id: &str) -> Result<Option<(u64, u64, u64)>, &'static str> {
    let mut found: Option<Option<Value>> = None;
    for path in events {
        for_each_jsonl(path, |event| {
            if text(&event, "/payload/type") == Some("session_usage_updated")
                && text(&event, "/payload/turn/id") == Some(turn_id)
            {
                // A matching update without `payload.turn.usage` is malformed evidence, never a
                // silent carry-over of the previous cumulative count.
                found = Some(event.pointer("/payload/turn/usage").cloned());
            }
        })?;
    }
    let Some(usage) = found else { return Ok(None) };
    let Some(usage) = usage else { return Err("malformed_usage_stream") };
    let input = req_u64(&usage, "inputTokens").ok_or("malformed_usage_stream")?;
    let output = req_u64(&usage, "outputTokens").ok_or("malformed_usage_stream")?;
    let cache_read = opt_u64(&usage, "cachedInputTokens").ok_or("malformed_usage_stream")?;
    Ok(Some((input, output, cache_read)))
}

/// The entry a unified-session read yields, or None when the store had nothing to say. A clean
/// terminated stop leaves `unknown_reason` unset so downstream totals count the recovered tokens;
/// `cost_usd: None` keeps `--max-usd` fail-closed and an absent export is a partial hard kill.
fn unified_entry(
    ctx: &Ctx,
    outcome: UnifiedOutcome,
    model: Option<String>,
    subagents: bool,
    clean_stop: bool,
) -> Option<AttemptUsage> {
    let (totals, source) = match outcome {
        UnifiedOutcome::Tokens { totals, source } => (totals, source),
        UnifiedOutcome::Broken { source, reason } => {
            let mut broken = ctx.base(source);
            broken.effective_model = model;
            broken.unknown_reason = Some(reason.into());
            return Some(broken);
        }
        UnifiedOutcome::Missing => return None,
    };
    let mut usage = ctx.base(source);
    // Vibe reports no cache-write counter; recording 0 keeps the entry an exact prior baseline for a
    // later attempt's cumulative `meta.json` delta.
    totals.apply(&mut usage);
    usage.effective_model = model;
    if subagents {
        usage.unknown_reason = Some("excludes_subagent_usage".into());
    } else if !clean_stop {
        usage.unknown_reason = Some("partial_session_meta".into());
    }
    Some(usage)
}

fn vibe_checkpoint(ctx: &Ctx) -> Option<Value> {
    let session = ctx.dir.join(format!("out{}/session", ctx.suffix));
    let current = read_json(&session.join("CURRENT"))?;
    let generation = text(&current, "/generation")?;
    read_json(&session.join("generations").join(generation).join("checkpoint.json"))?
        .get("committed_token_usage")
        .cloned()
}

fn codex(ctx: &Ctx, native: Option<&Native>, home: &Path) -> AttemptUsage {
    let thread_id = match native {
        Some(Native::Script(ScriptNative::Codex { thread_id, .. })) => Some(thread_id.as_str()),
        _ => None,
    };
    let rollout = thread_id.and_then(|id| codex_rollout(ctx, id, home));
    let stream = codex_stream(ctx);
    let (bound, exact, reason) = match stream {
        // Each resume writes a fresh events file, so turn.completed sums are per-attempt already.
        CodexStream::Complete(totals) => {
            let mut usage = ctx.base("codex_events");
            totals.apply(&mut usage);
            usage.effective_model = rollout.and_then(|rollout| rollout.model);
            return usage;
        }
        CodexStream::Partial { bound, exact, reason } => (bound, exact, reason),
        CodexStream::Empty => (None, false, "no_turn_completed_or_rollout"),
    };
    // Killed, stopped, failed or partial: the rollout's cumulative token_count is the only usage left.
    if let Some(rollout) = rollout {
        let mut usage = ctx.base("codex_rollout");
        match rollout.total.as_ref().and_then(codex_total) {
            None => usage.unknown_reason = Some("no_token_count_in_rollout".into()),
            Some(total) => match ctx.delta(total) {
                Ok(delta) => {
                    // Never replace a proven completed-turn lower bound with a smaller rollout delta.
                    if let Some(lower) = bound
                        && (delta.input < lower.input || delta.output < lower.output)
                    {
                        let mut partial = ctx.base("codex_events");
                        lower.apply(&mut partial);
                        partial.effective_model = rollout.model;
                        partial.unknown_reason = Some(reason.into());
                        return partial;
                    }
                    if ctx.attempt.get() == 1 || delta.input > 0 || delta.output > 0 {
                        delta.apply(&mut usage);
                        usage.effective_model = rollout.model;
                    } else {
                        // Cumulative equals the prior baseline: the resume died before any new token
                        // count; only a turn_context beyond the prior attempts is this attempt's.
                        usage.unknown_reason = Some("no_attempt_usage_in_rollout".into());
                        if rollout.turn_contexts > ctx.prior.len() {
                            usage.effective_model = rollout.model;
                        }
                    }
                }
                Err(reason) => usage.unknown_reason = Some(reason.into()),
            },
        }
        if rollout.malformed && usage.unknown_reason.is_none() {
            usage.unknown_reason = Some("malformed_usage_stream".into());
        }
        return usage;
    }
    if matches!(stream, CodexStream::Empty) {
        return ctx.unavailable("no_turn_completed_or_rollout");
    }
    // Partial events and no rollout: keep the consistent turns as an explicit lower bound.
    let mut usage = ctx.base("codex_events");
    if exact && let Some(turns) = bound {
        turns.apply(&mut usage);
    }
    usage.unknown_reason = Some(reason.into());
    usage
}

/// What the attempt's own `events<N>.jsonl` proved about its turns.
enum CodexStream {
    Complete(Totals),
    /// Not final: `reason` keeps the entry partial, and `bound` is the completed turns' sum,
    /// which is this attempt's own usage only when every completed turn was consistent (`exact`).
    Partial {
        bound: Option<Totals>,
        exact: bool,
        reason: &'static str,
    },
    Empty,
}

fn codex_stream(ctx: &Ctx) -> CodexStream {
    let mut turns = Some(Totals::default());
    let mut completed = 0u32;
    let mut open = 0u32;
    let mut unfinished = false;
    let mut malformed = false;
    let mut turn_inconsistent = false;
    let clean = for_each_jsonl(&ctx.dir.join(format!("events{}.jsonl", ctx.suffix)), |event| {
        match text(&event, "/type") {
            Some("turn.started") => open += 1,
            Some("turn.failed") => unfinished = true,
            Some("turn.completed") => {
                open = open.saturating_sub(1);
                // A turn.completed without a valid usage payload must not count as zero tokens.
                match event.get("usage").and_then(codex_total) {
                    Some(total) if total.invariant_ok() => {
                        completed += 1;
                        turns = turns.and_then(|sum| sum.checked_add(total));
                    }
                    Some(_) => turn_inconsistent = true,
                    None => malformed = true,
                }
            }
            _ => {}
        }
    })
    .is_ok();
    let consistent = !turn_inconsistent && turns.is_some_and(Totals::invariant_ok);
    let bound = turns.filter(|sum| completed > 0 && sum.invariant_ok());
    let reason = if !consistent {
        Some("inconsistent_usage_totals")
    } else if malformed || !clean {
        Some("malformed_usage_stream")
    } else if unfinished || open > 0 {
        Some("incomplete_codex_stream")
    } else {
        None
    };
    match (bound, reason) {
        (Some(totals), None) => CodexStream::Complete(totals),
        (bound, Some(reason)) => CodexStream::Partial { bound, exact: consistent, reason },
        (_, None) => CodexStream::Empty,
    }
}

fn codex_total(value: &Value) -> Option<Totals> {
    Some(Totals {
        input: req_u64(value, "input_tokens")?,
        output: req_u64(value, "output_tokens")?,
        cache_read: opt_u64(value, "cached_input_tokens")?,
        cache_write: opt_u64(value, "cache_write_input_tokens")?,
    })
}

struct Rollout {
    model: Option<String>,
    total: Option<Value>,
    turn_contexts: usize,
    malformed: bool,
}

fn codex_rollout(ctx: &Ctx, thread_id: &str, home: &Path) -> Option<Rollout> {
    let path = find_rollout(&home.join("sessions"), thread_id, ctx.created_at)?;
    let mut rollout = Rollout { model: None, total: None, turn_contexts: 0, malformed: false };
    rollout.malformed = for_each_jsonl(&path, |event| match text(&event, "/type") {
        Some("turn_context") => {
            rollout.turn_contexts += 1;
            if let Some(model) = text(&event, "/payload/model") {
                rollout.model = Some(model.to_owned());
            }
        }
        Some("event_msg") if text(&event, "/payload/type") == Some("token_count") => {
            if let Some(total) = event.pointer("/payload/info/total_token_usage") {
                rollout.total = Some(total.clone());
            }
        }
        _ => {}
    })
    .is_err();
    Some(rollout)
}

/// The rollout file for `thread_id`: created_at day +/-1 first, then a bounded sessions walk.
fn find_rollout(sessions: &Path, thread_id: &str, created_at: &str) -> Option<PathBuf> {
    for dir in rollout_dirs(sessions, created_at) {
        if let Some(found) = find_in_dir(&dir, thread_id) {
            return Some(found);
        }
    }
    bounded_walk(sessions, thread_id, &mut 4096)
}

fn rollout_dirs(sessions: &Path, created_at: &str) -> Vec<PathBuf> {
    let Some((year, month, day)) = parse_ymd(created_at) else { return Vec::new() };
    let Ok(month) = time::Month::try_from(month) else { return Vec::new() };
    let Ok(date) = time::Date::from_calendar_date(year, month, day) else { return Vec::new() };
    [-1i64, 0, 1]
        .into_iter()
        .filter_map(|offset| date.checked_add(time::Duration::days(offset)))
        .map(|day| sessions.join(format!("{:04}/{:02}/{:02}", day.year(), day.month() as u8, day.day())))
        .collect()
}

fn parse_ymd(created_at: &str) -> Option<(i32, u8, u8)> {
    let date = created_at.get(..10)?;
    let (year, rest) = date.split_once('-')?;
    let (month, day) = rest.split_once('-')?;
    Some((year.parse().ok()?, month.parse().ok()?, day.parse().ok()?))
}

fn is_rollout(path: &Path, thread_id: &str) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.contains(thread_id) && name.ends_with(".jsonl"))
}

fn find_in_dir(dir: &Path, thread_id: &str) -> Option<PathBuf> {
    fs::read_dir(dir).ok()?.filter_map(Result::ok).map(|entry| entry.path()).find(|path| is_rollout(path, thread_id))
}

fn bounded_walk(dir: &Path, thread_id: &str, budget: &mut usize) -> Option<PathBuf> {
    for entry in fs::read_dir(dir).ok()?.filter_map(Result::ok) {
        if *budget == 0 {
            return None;
        }
        *budget -= 1;
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = bounded_walk(&path, thread_id, budget) {
                return Some(found);
            }
        } else if is_rollout(&path, thread_id) {
            return Some(path);
        }
    }
    None
}

fn claude(ctx: &Ctx, native: Option<&Native>) -> AttemptUsage {
    let Some(Native::Claude(native)) = native else {
        return ctx.unavailable("launch_failed");
    };
    let profile = native.profile.clone().unwrap_or_else(|| process::home().join(".claude"));
    let Some(transcript) = find_transcript(&profile, &native.session_id) else {
        return ctx.unavailable("missing_claude_transcript");
    };
    let mut cost_state: Option<Value> = None;
    let mut stale_cost_state = false;
    let mut messages: BTreeMap<String, ClaudeMsg> = BTreeMap::new();
    let mut bad_unkeyed_assistant = false;
    let mut model: Option<String> = None;
    let malformed = for_each_jsonl(&transcript, |event| match text(&event, "/type") {
        Some("cost-state") => {
            cost_state = Some(event);
            stale_cost_state = false;
        }
        Some("assistant") => {
            stale_cost_state |= cost_state.is_some();
            let usage = event.pointer("/message/usage").and_then(assistant_totals);
            match (usage, text(&event, "/message/id")) {
                // Repeated message ids keep the last valid usage; malformed never overwrites valid.
                (Some(totals), Some(id)) => {
                    messages.insert(id.to_owned(), ClaudeMsg::Usage(totals));
                }
                // A message lacking valid usage fails closed unless another block of the same id
                // supplies it.
                (None, Some(id)) => {
                    messages.entry(id.to_owned()).or_insert(ClaudeMsg::Bad);
                }
                (_, None) => bad_unkeyed_assistant = true,
            }
            if event.get("isSidechain").and_then(Value::as_bool) != Some(true)
                && let Some(observed) = text(&event, "/message/model")
            {
                model = Some(observed.to_owned());
            }
        }
        _ => {}
    })
    .is_err();
    let parsed = (!stale_cost_state).then(|| cost_state.as_ref().and_then(cost_state_totals)).flatten();
    let (source, totals, cost, dominant) = match parsed {
        Some((totals, dominant, cost)) => ("claude_cost_state", totals, cost, dominant),
        None if messages.values().any(|message| matches!(message, ClaudeMsg::Usage(_))) => {
            let totals = messages.values().try_fold(Totals::default(), |sum, message| match message {
                ClaudeMsg::Usage(entry) => sum.checked_add(*entry),
                ClaudeMsg::Bad => Some(sum),
            });
            let Some(totals) = totals else { return ctx.unavailable("inconsistent_usage_totals") };
            ("claude_transcript", totals, None, None)
        }
        None if cost_state.is_some() || bad_unkeyed_assistant || !messages.is_empty() => {
            return ctx.unavailable("malformed_usage_stream");
        }
        None => return ctx.unavailable("no_usage_in_transcript"),
    };
    let mut usage = ctx.base(source);
    // The last main-thread assistant model catches gateway rewrites; dominant cost-state model is the fallback.
    usage.effective_model = model.or_else(|| dominant.map(|(_, name)| name));
    let transcript = source == "claude_transcript";
    let mixed_sources = transcript && ctx.prior.iter().any(|usage| usage.source != source);
    if mixed_sources {
        // Subtracting a cost-state baseline (which includes auxiliary models) from assistant-only
        // transcript totals can undercount; stay partial and upgrade once the new cost-state flushes.
        usage.unknown_reason = Some("mixed_claude_usage_sources".into());
    } else {
        match ctx.delta(totals) {
            Ok(delta) => {
                delta.apply(&mut usage);
                usage.cost_usd = ctx.delta_cost(cost);
            }
            Err(reason) => usage.unknown_reason = Some(reason.into()),
        }
    }
    let unresolved_bad =
        transcript && (bad_unkeyed_assistant || messages.values().any(|message| matches!(message, ClaudeMsg::Bad)));
    if (unresolved_bad || malformed) && usage.unknown_reason.is_none() {
        usage.unknown_reason = Some("malformed_usage_stream".into());
    }
    usage
}

/// One assistant message's usage, or the record that it had none.
enum ClaudeMsg {
    Usage(Totals),
    Bad,
}

type CostState = (Totals, Option<(u64, String)>, Option<f64>);

/// Cumulative totals, dominant model and cost; None when `modelUsage` is missing, empty or malformed.
fn cost_state_totals(state: &Value) -> Option<CostState> {
    let models = state.get("modelUsage")?.as_object()?;
    if models.is_empty() {
        return None;
    }
    let mut totals = Totals::default();
    let mut dominant: Option<(u64, String)> = None;
    for (name, usage) in models {
        let input = req_u64(usage, "inputTokens")?;
        let output = req_u64(usage, "outputTokens")?;
        let read = opt_u64(usage, "cacheReadInputTokens")?;
        let write = opt_u64(usage, "cacheCreationInputTokens")?;
        // Anthropic reports uncached input only; normalize to total input tokens.
        totals = totals.checked_add(Totals {
            input: input.checked_add(read)?.checked_add(write)?,
            output,
            cache_read: read,
            cache_write: write,
        })?;
        let volume = input.checked_add(output)?;
        if dominant.as_ref().is_none_or(|(best, _)| volume > *best) {
            dominant = Some((volume, name.clone()));
        }
    }
    let cost = (state.get("hasUnknownModelCost").and_then(Value::as_bool) != Some(true))
        .then(|| clean_cost(state.get("totalCostUSD").and_then(Value::as_f64)))
        .flatten();
    Some((totals, dominant, cost))
}

/// One assistant message's usage, normalized to total input tokens like cost-state entries.
fn assistant_totals(usage: &Value) -> Option<Totals> {
    let input = req_u64(usage, "input_tokens")?;
    let output = req_u64(usage, "output_tokens")?;
    let read = opt_u64(usage, "cache_read_input_tokens")?;
    let write = opt_u64(usage, "cache_creation_input_tokens")?;
    Some(Totals { input: input.checked_add(read)?.checked_add(write)?, output, cache_read: read, cache_write: write })
}

fn find_transcript(profile: &Path, session_id: &str) -> Option<PathBuf> {
    fs::read_dir(profile.join("projects"))
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path().join(format!("{session_id}.jsonl")))
        .find(|path| path.is_file())
}

fn agy(ctx: &Ctx) -> AttemptUsage {
    // Agy's event schema is not empirically verified; never guess its fields.
    let mut usage = ctx.base("agy_events");
    usage.unknown_reason = Some("executor_does_not_report_usage".into());
    usage
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runs::ObservationStore;
    use crate::store::Store;
    use serde_json::json;

    const CREATED: &str = "2026-12-27T23:50:52Z";
    const ONE: NonZeroU32 = NonZeroU32::MIN;

    fn make_run(launch: Value, attempt: u32, created_at: &str) -> Run {
        serde_json::from_value(json!({
            "id": "r1", "name": "r1", "repo": ".", "brief": "brief.md",
            "launch": launch, "attempt": attempt, "authorized_paths": [],
            "verifications": [], "created_at": created_at,
        }))
        .unwrap()
    }

    fn vibe_launched() -> Value {
        json!({"state": "launched", "native": {"executor": "vibe", "session_id": "s-1", "pid": 41}, "intent": {"state": "running"}})
    }

    fn claude_launched(profile: &Path) -> Value {
        json!({"state": "launched", "native": {"executor": "claude", "id": "a1", "session_id": "sess-1", "profile": profile}, "intent": {"state": "running"}})
    }

    fn agy_launched() -> Value {
        json!({"state": "launched", "native": {"executor": "agy", "conversation_id": "c-1", "pid": 43}, "intent": {"state": "running"}})
    }

    fn codex_native() -> Native {
        Native::Script(ScriptNative::Codex { thread_id: "t-1".into(), pid: NonZeroU32::new(42).unwrap() })
    }

    fn ctx<'a>(dir: &'a Path, attempt: u32, prior: &'a [AttemptUsage], created_at: &'a str) -> Ctx<'a> {
        Ctx {
            attempt: NonZeroU32::new(attempt).unwrap(),
            suffix: if attempt == 1 { String::new() } else { attempt.to_string() },
            dir,
            prior,
            created_at,
        }
    }

    fn write_jsonl(path: &Path, lines: &[Value]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text = lines.iter().map(|line| line.to_string()).collect::<Vec<_>>().join("\n") + "\n";
        fs::write(path, text).unwrap();
    }

    fn finished_export() -> Value {
        json!({
            "outcome": "finished",
            "usage": {"input_tokens": 692309, "output_tokens": 10922, "cached_input_tokens": 584647, "total_tokens": 703231},
            "cost_usd": 2.987676,
            "config": {"active_model": "claude-opus-5-5-custom", "models": {"claude-opus-5-5-custom": {"name": "azure_ai/claude-opus-5-5"}}},
        })
    }

    fn write_vibe_export(dir: &Path, suffix: &str, export: Value) {
        let out = dir.join(format!("out{suffix}"));
        fs::create_dir_all(&out).unwrap();
        fs::write(out.join("export.json"), export.to_string()).unwrap();
    }

    fn write_rollout(home: &Path, created_at: &str, thread_id: &str, lines: &[Value]) {
        let (year, month, day) = parse_ymd(created_at).unwrap();
        let dir = home.join("sessions").join(format!("{year:04}/{month:02}/{day:02}"));
        write_jsonl(&dir.join(format!("rollout-2026-12-27T23-50-52-{thread_id}.jsonl")), lines);
    }

    fn write_transcript(profile: &Path, session_id: &str, lines: &[Value]) {
        write_jsonl(&profile.join("projects").join("-repo").join(format!("{session_id}.jsonl")), lines);
    }

    fn assistant(id: &str, model: &str, sidechain: bool, input: u64, output: u64, read: u64, write: u64) -> Value {
        json!({
            "type": "assistant", "isSidechain": sidechain,
            "message": {"id": id, "model": model, "usage": {
                "input_tokens": input, "output_tokens": output,
                "cache_read_input_tokens": read, "cache_creation_input_tokens": write,
            }},
        })
    }

    #[test]
    fn vibe_export_reports_total_tokens_cost_and_canonical_model() {
        let temp = tempfile::tempdir().unwrap();
        write_vibe_export(temp.path(), "", finished_export());
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "vibe_export");
        assert_eq!(usage.effective_model.as_deref(), Some("azure_ai/claude-opus-5-5"));
        assert_eq!(usage.input_tokens, Some(692309));
        assert_eq!(usage.output_tokens, Some(10922));
        assert_eq!(usage.cache_read_tokens, Some(584647));
        assert_eq!(usage.cache_write_tokens, None);
        assert_eq!(usage.cost_usd, Some(2.987676));
        assert_eq!(usage.unknown_reason, None);
    }

    #[test]
    fn vibe_export_falls_back_to_the_alias_and_fails_closed_on_null_usage() {
        let temp = tempfile::tempdir().unwrap();
        // Alias fallback when models[active].name is absent.
        write_vibe_export(
            temp.path(),
            "",
            json!({
                "outcome": "finished",
                "usage": {"input_tokens": 10, "output_tokens": 5, "cached_input_tokens": 3},
                "cost_usd": 0.0,
                "config": {"active_model": "alias-1", "models": {}},
            }),
        );
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.effective_model.as_deref(), Some("alias-1"));
        assert_eq!(usage.cost_usd, Some(0.0));
        assert_eq!(usage.unknown_reason, None);
        // usage_error shape: null usage and config.
        write_vibe_export(
            temp.path(),
            "",
            json!({
                "outcome": "usage_error", "usage": null, "cost_usd": null, "config": null,
            }),
        );
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "vibe_export");
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.effective_model, None);
        assert_eq!(usage.cost_usd, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("export_usage_null"));
    }

    #[test]
    fn vibe_checkpoint_recovers_partial_tokens_when_export_is_missing() {
        let temp = tempfile::tempdir().unwrap();
        let session = temp.path().join("out/session");
        fs::create_dir_all(session.join("generations/0000000000000476")).unwrap();
        fs::write(session.join("CURRENT"), json!({"generation": "0000000000000476"}).to_string()).unwrap();
        fs::write(
            session.join("generations/0000000000000476/checkpoint.json"),
            json!({"committed_token_usage": {"input_tokens": 692309, "output_tokens": 10922, "cached_input_tokens": 584647}}).to_string(),
        )
        .unwrap();
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "vibe_checkpoint");
        assert_eq!(usage.input_tokens, Some(692309));
        assert_eq!(usage.output_tokens, Some(10922));
        assert_eq!(usage.cache_read_tokens, Some(584647));
        assert_eq!(usage.effective_model, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("partial_checkpoint_only"));
        // Attempt 2 reads out2/, not out/.
        let usage = extract(&make_run(vibe_launched(), 2, CREATED), NonZeroU32::new(2).unwrap(), temp.path());
        assert_eq!(usage.source, "unavailable");
        assert_eq!(usage.unknown_reason.as_deref(), Some("missing_export_json"));
    }

    #[test]
    fn clean_cost_rejects_non_finite_and_negative_values() {
        assert_eq!(clean_cost(Some(2.5)), Some(2.5));
        assert_eq!(clean_cost(Some(0.0)), Some(0.0));
        assert_eq!(clean_cost(Some(-1.0)), None);
        assert_eq!(clean_cost(Some(f64::NAN)), None);
        assert_eq!(clean_cost(Some(f64::INFINITY)), None);
        assert_eq!(clean_cost(None), None);
    }

    #[test]
    fn codex_events_sum_completed_turns_and_enrich_model_from_rollout() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_jsonl(
            &temp.path().join("events.jsonl"),
            &[
                json!({"type": "turn.completed", "usage": {"input_tokens": 100, "cached_input_tokens": 60, "cache_write_input_tokens": 30, "output_tokens": 10}}),
                json!({"type": "turn.completed", "usage": {"input_tokens": 50, "cached_input_tokens": 20, "cache_write_input_tokens": 10, "output_tokens": 5}}),
            ],
        );
        write_rollout(
            home.path(),
            CREATED,
            "t-1",
            &[json!({"type": "turn_context", "payload": {"model": "azure_ai/gpt-6.3-astra"}})],
        );
        let native = codex_native();
        let usage = codex(&ctx(temp.path(), 1, &[], CREATED), Some(&native), home.path());
        assert_eq!(usage.source, "codex_events");
        assert_eq!(usage.input_tokens, Some(150));
        assert_eq!(usage.output_tokens, Some(15));
        assert_eq!(usage.cache_read_tokens, Some(80));
        assert_eq!(usage.cache_write_tokens, Some(40));
        assert_eq!(usage.cost_usd, None);
        assert_eq!(usage.effective_model.as_deref(), Some("azure_ai/gpt-6.3-astra"));
        assert_eq!(usage.unknown_reason, None);
    }

    #[test]
    fn codex_killed_attempt_falls_back_to_rollout_token_count() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_jsonl(&temp.path().join("events.jsonl"), &[json!({"type": "turn.failed"})]);
        write_rollout(
            home.path(),
            CREATED,
            "t-1",
            &[
                json!({"type": "turn_context", "payload": {"model": "azure_ai/gpt-6.3-astra"}}),
                json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": {
                    "input_tokens": 96886, "cached_input_tokens": 69678, "cache_write_input_tokens": 27193, "output_tokens": 1059,
                }}}}),
            ],
        );
        let native = codex_native();
        let usage = codex(&ctx(temp.path(), 1, &[], CREATED), Some(&native), home.path());
        assert_eq!(usage.source, "codex_rollout");
        assert_eq!(usage.input_tokens, Some(96886));
        assert_eq!(usage.output_tokens, Some(1059));
        assert_eq!(usage.cache_read_tokens, Some(69678));
        assert_eq!(usage.cache_write_tokens, Some(27193));
        assert_eq!(usage.effective_model.as_deref(), Some("azure_ai/gpt-6.3-astra"));
        assert_eq!(usage.unknown_reason, None);
    }

    fn prior_entry(attempt: u32, input: u64, output: u64, read: u64, write: u64, cost: Option<f64>) -> AttemptUsage {
        AttemptUsage {
            attempt: NonZeroU32::new(attempt).unwrap(),
            effective_model: None,
            input_tokens: Some(input),
            output_tokens: Some(output),
            cache_read_tokens: Some(read),
            cache_write_tokens: Some(write),
            cost_usd: cost,
            source: "codex_events".into(),
            unknown_reason: None,
        }
    }

    #[test]
    fn codex_rollout_attempt_two_subtracts_prior_baseline_or_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        write_rollout(
            home.path(),
            CREATED,
            "t-1",
            &[json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": {
                "input_tokens": 250, "cached_input_tokens": 150, "cache_write_input_tokens": 45, "output_tokens": 25,
            }}}})],
        );
        let native = codex_native();
        let prior = [prior_entry(1, 100, 10, 60, 30, None)];
        let usage = codex(&ctx(temp.path(), 2, &prior, CREATED), Some(&native), home.path());
        assert_eq!(usage.source, "codex_rollout");
        assert_eq!(usage.input_tokens, Some(150));
        assert_eq!(usage.output_tokens, Some(15));
        assert_eq!(usage.cache_read_tokens, Some(90));
        assert_eq!(usage.cache_write_tokens, Some(15));
        assert_eq!(usage.unknown_reason, None);
        // No recorded prior attempt: fail closed instead of charging the cumulative total.
        let usage = codex(&ctx(temp.path(), 2, &[], CREATED), Some(&native), home.path());
        assert_eq!(usage.source, "codex_rollout");
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("missing_prior_attempt_baseline"));
    }

    #[test]
    fn codex_without_events_or_rollout_is_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let native = codex_native();
        let usage = codex(&ctx(temp.path(), 1, &[], CREATED), Some(&native), home.path());
        assert_eq!(usage.source, "unavailable");
        assert_eq!(usage.unknown_reason.as_deref(), Some("no_turn_completed_or_rollout"));
        assert_eq!(usage.input_tokens, None);
    }

    #[test]
    fn claude_cost_state_normalizes_total_input_and_catches_gateway_rewrites() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        write_transcript(
            &profile,
            "sess-1",
            &[
                assistant("m1", "vertex_ai/gemini-4-neon", false, 18, 10011, 609028, 87180),
                json!({
                    "type": "cost-state", "totalCostUSD": 1.7931436, "hasUnknownModelCost": false,
                    "modelUsage": {
                        "azure_ai/claude-opus-5-5": {"inputTokens": 202523, "outputTokens": 30708, "cacheReadInputTokens": 1439615, "cacheCreationInputTokens": 0},
                        "claude-sonnet-5[1m]": {"inputTokens": 35795, "outputTokens": 306, "cacheReadInputTokens": 31593, "cacheCreationInputTokens": 0},
                    },
                }),
            ],
        );
        let usage = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "claude_cost_state");
        // Total input = uncached + cache_read + cache_write, summed across every model.
        assert_eq!(usage.input_tokens, Some(202523 + 1439615 + 35795 + 31593));
        assert_eq!(usage.output_tokens, Some(30708 + 306));
        assert_eq!(usage.cache_read_tokens, Some(1439615 + 31593));
        assert_eq!(usage.cache_write_tokens, Some(0));
        assert_eq!(usage.cost_usd, Some(1.7931436));
        // The assistant message model catches the gateway rewrite, not the requested model.
        assert_eq!(usage.effective_model.as_deref(), Some("vertex_ai/gemini-4-neon"));
        assert_eq!(usage.unknown_reason, None);
    }

    #[test]
    fn claude_cost_state_drops_cost_when_model_cost_is_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        write_transcript(
            &profile,
            "sess-1",
            &[json!({
                "type": "cost-state", "totalCostUSD": 1.5, "hasUnknownModelCost": true,
                "modelUsage": {"m": {"inputTokens": 10, "outputTokens": 5, "cacheReadInputTokens": 2, "cacheCreationInputTokens": 1}},
            })],
        );
        let usage = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "claude_cost_state");
        assert_eq!(usage.cost_usd, None);
        assert_eq!(usage.input_tokens, Some(13));
        // No assistant message: the dominant cost-state model is the fallback.
        assert_eq!(usage.effective_model.as_deref(), Some("m"));
        assert_eq!(usage.unknown_reason, None);
    }

    #[test]
    fn claude_transcript_dedupes_repeated_message_ids() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        write_transcript(
            &profile,
            "sess-1",
            &[
                assistant("m1", "real/model", false, 18, 100, 1000, 50),
                // The same message id repeats per content block; it must count once.
                assistant("m1", "real/model", false, 18, 100, 1000, 50),
                assistant("m2", "sub/model", true, 7, 33, 70, 5),
            ],
        );
        let usage = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "claude_transcript");
        assert_eq!(usage.input_tokens, Some(18 + 1000 + 50 + 7 + 70 + 5));
        assert_eq!(usage.output_tokens, Some(133));
        assert_eq!(usage.cache_read_tokens, Some(1070));
        assert_eq!(usage.cache_write_tokens, Some(55));
        assert_eq!(usage.cost_usd, None);
        // Sidechain messages charge tokens but never set the effective model.
        assert_eq!(usage.effective_model.as_deref(), Some("real/model"));
        assert_eq!(usage.unknown_reason, None);
    }

    #[test]
    fn claude_attempt_two_subtracts_prior_totals_or_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        write_transcript(
            &profile,
            "sess-1",
            &[json!({
                "type": "cost-state", "totalCostUSD": 3.0, "hasUnknownModelCost": false,
                "modelUsage": {"m": {"inputTokens": 200, "outputTokens": 30, "cacheReadInputTokens": 90, "cacheCreationInputTokens": 15}},
            })],
        );
        let mut run = make_run(claude_launched(&profile), 2, CREATED);
        run.upsert_attempt_usage(prior_entry(1, 100, 10, 40, 5, None));
        let usage = extract(&run, NonZeroU32::new(2).unwrap(), temp.path());
        assert_eq!(usage.attempt.get(), 2);
        assert_eq!(usage.input_tokens, Some(205));
        assert_eq!(usage.output_tokens, Some(20));
        assert_eq!(usage.cache_read_tokens, Some(50));
        assert_eq!(usage.cache_write_tokens, Some(10));
        assert_eq!(usage.unknown_reason, None);
        // Without the prior attempt recorded, the cumulative total must not be charged.
        let run = make_run(claude_launched(&profile), 2, CREATED);
        let usage = extract(&run, NonZeroU32::new(2).unwrap(), temp.path());
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("missing_prior_attempt_baseline"));
    }

    #[test]
    fn claude_missing_transcript_and_empty_transcript_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        let usage = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "unavailable");
        assert_eq!(usage.unknown_reason.as_deref(), Some("missing_claude_transcript"));
        write_transcript(&profile, "sess-1", &[json!({"type": "user", "message": {"role": "user"}})]);
        let usage = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "unavailable");
        assert_eq!(usage.unknown_reason.as_deref(), Some("no_usage_in_transcript"));
        // A failed launch has no recorded session id at all.
        let failed = json!({"state": "failed", "target": {"executor": "claude", "profile": profile}, "error": {"message": "m", "remediation": "r"}});
        let usage = extract(&make_run(failed, 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "unavailable");
        assert_eq!(usage.unknown_reason.as_deref(), Some("launch_failed"));
    }

    #[test]
    fn agy_never_guesses_usage() {
        let temp = tempfile::tempdir().unwrap();
        let usage = extract(&make_run(agy_launched(), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "agy_events");
        assert_eq!(usage.unknown_reason.as_deref(), Some("executor_does_not_report_usage"));
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.effective_model, None);
    }

    #[test]
    fn maybe_record_ignores_read_stores_non_terminal_states_and_unsettled_launches() {
        let temp = tempfile::tempdir().unwrap();
        write_vibe_export(temp.path(), "", finished_export());
        // Read-only snapshot: nothing recorded, not even in memory.
        let mut run = make_run(vibe_launched(), 1, CREATED);
        maybe_record(&mut run, temp.path(), State::Finished, &ObservationStore::Read(temp.path()));
        assert!(run.attempt_usage.is_empty());
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().to_path_buf()).unwrap();
        let (_id, locked) = store.create().unwrap();
        write_vibe_export(&locked.dir, "", finished_export());
        // Non-terminal observation.
        let mut run = make_run(vibe_launched(), 1, CREATED);
        maybe_record(&mut run, &locked.dir, State::Running, &ObservationStore::Write(&locked));
        assert!(run.attempt_usage.is_empty());
        // Unsettled launch identity (pending resume), even with a terminal state.
        let pending = json!({
            "state": "pending_resume",
            "previous": {"executor": "vibe", "session_id": "s-1", "pid": 41},
            "attempt": 2, "error": null,
        });
        let mut run = make_run(pending, 1, CREATED);
        maybe_record(&mut run, &locked.dir, State::Finished, &ObservationStore::Write(&locked));
        assert!(run.attempt_usage.is_empty());
    }

    #[test]
    fn maybe_record_persists_on_write_and_skips_finalized_entries() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().to_path_buf()).unwrap();
        let (_id, locked) = store.create().unwrap();
        write_vibe_export(&locked.dir, "", finished_export());
        let mut run = make_run(vibe_launched(), 1, CREATED);
        maybe_record(&mut run, &locked.dir, State::Finished, &ObservationStore::Write(&locked));
        assert_eq!(run.attempt_usage.len(), 1);
        let saved: Run = serde_json::from_slice(&fs::read(locked.dir.join("run.json")).unwrap()).unwrap();
        assert_eq!(saved.attempt_usage.len(), 1);
        assert_eq!(saved.attempt_usage[0].source, "vibe_export");
        // A finalized entry is never re-extracted, even if the artifact changes.
        write_vibe_export(
            &locked.dir,
            "",
            json!({
                "outcome": "finished",
                "usage": {"input_tokens": 1, "output_tokens": 1, "cached_input_tokens": 0},
                "cost_usd": 9.9, "config": null,
            }),
        );
        maybe_record(&mut run, &locked.dir, State::Finished, &ObservationStore::Write(&locked));
        assert_eq!(run.attempt_usage[0].input_tokens, Some(692309));
        assert_eq!(run.attempt_usage[0].cost_usd, Some(2.987676));
    }

    #[test]
    fn maybe_record_upgrades_partial_and_transcript_entries_in_place() {
        let root = tempfile::tempdir().unwrap();
        let store = Store::at(root.path().to_path_buf()).unwrap();
        let (_id, locked) = store.create().unwrap();
        // A partial checkpoint entry upgrades once export.json appears.
        let session = locked.dir.join("out/session");
        fs::create_dir_all(session.join("generations/g1")).unwrap();
        fs::write(session.join("CURRENT"), json!({"generation": "g1"}).to_string()).unwrap();
        fs::write(
            session.join("generations/g1/checkpoint.json"),
            json!({"committed_token_usage": {"input_tokens": 10, "output_tokens": 5, "cached_input_tokens": 3}})
                .to_string(),
        )
        .unwrap();
        let mut run = make_run(vibe_launched(), 1, CREATED);
        maybe_record(&mut run, &locked.dir, State::Finished, &ObservationStore::Write(&locked));
        assert_eq!(run.attempt_usage[0].source, "vibe_checkpoint");
        write_vibe_export(&locked.dir, "", finished_export());
        maybe_record(&mut run, &locked.dir, State::Finished, &ObservationStore::Write(&locked));
        assert_eq!(run.attempt_usage.len(), 1);
        assert_eq!(run.attempt_usage[0].source, "vibe_export");
        assert_eq!(run.attempt_usage[0].unknown_reason, None);
        // A claude_transcript entry upgrades to claude_cost_state when cost-state flushes.
        let profile = locked.dir.join("profile");
        write_transcript(&profile, "sess-1", &[assistant("m1", "real/model", false, 18, 100, 1000, 50)]);
        let mut run = make_run(claude_launched(&profile), 1, CREATED);
        maybe_record(&mut run, &locked.dir, State::Finished, &ObservationStore::Write(&locked));
        assert_eq!(run.attempt_usage[0].source, "claude_transcript");
        write_transcript(
            &profile,
            "sess-1",
            &[
                assistant("m1", "real/model", false, 18, 100, 1000, 50),
                json!({
                    "type": "cost-state", "totalCostUSD": 0.5, "hasUnknownModelCost": false,
                    "modelUsage": {"real/model": {"inputTokens": 18, "outputTokens": 100, "cacheReadInputTokens": 1000, "cacheCreationInputTokens": 50}},
                }),
            ],
        );
        maybe_record(&mut run, &locked.dir, State::Finished, &ObservationStore::Write(&locked));
        assert_eq!(run.attempt_usage.len(), 1);
        assert_eq!(run.attempt_usage[0].source, "claude_cost_state");
        assert_eq!(run.attempt_usage[0].cost_usd, Some(0.5));
        // And the upgraded entry is final: further observations leave it alone.
        maybe_record(&mut run, &locked.dir, State::Finished, &ObservationStore::Write(&locked));
        assert_eq!(run.attempt_usage.len(), 1);
        assert_eq!(run.attempt_usage[0].source, "claude_cost_state");
    }

    #[test]
    fn claude_stale_cost_state_stays_on_upgradeable_transcript() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        let cost_state = |input: u64, output: u64, cost: f64| {
            json!({
                "type": "cost-state", "totalCostUSD": cost, "hasUnknownModelCost": false,
                "modelUsage": {"real/model": {"inputTokens": input, "outputTokens": output, "cacheReadInputTokens": 0, "cacheCreationInputTokens": 0}},
            })
        };
        // Attempt 1 settles with its cost-state flushed.
        write_transcript(
            &profile,
            "sess-1",
            &[assistant("m1", "real/model", false, 100, 10, 0, 0), cost_state(100, 10, 1.25)],
        );
        let first = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(first.source, "claude_cost_state");
        assert_eq!(first.input_tokens, Some(100));
        assert_eq!(first.cost_usd, Some(1.25));
        // Attempt 2 settles after a new assistant message but before the new cost-state
        // flushes: even when attempt 1 assistant (80/8) differed from attempt 1 cost-state
        // (100/10, e.g. background sonnet calls), the fallback never publishes an undercounted
        // 30/3 complete result; it stays upgradeable until attempt 2's cost-state flushes.
        write_transcript(
            &profile,
            "sess-1",
            &[
                assistant("m1", "real/model", false, 80, 8, 0, 0),
                cost_state(100, 10, 1.25),
                assistant("m2", "real/model", false, 50, 5, 0, 0),
            ],
        );
        let mut run = make_run(claude_launched(&profile), 2, CREATED);
        run.upsert_attempt_usage(prior_entry(1, 100, 10, 0, 0, Some(1.25)));
        let second = extract(&run, NonZeroU32::new(2).unwrap(), temp.path());
        assert_eq!(second.source, "claude_transcript");
        assert_eq!(second.input_tokens, None);
        assert_eq!(second.unknown_reason.as_deref(), Some("mixed_claude_usage_sources"));
        // Same-source prior claude_transcript still computes an exact delta cleanly.
        let mut same_src_run = make_run(claude_launched(&profile), 2, CREATED);
        let mut p1_tx = prior_entry(1, 80, 8, 0, 0, None);
        p1_tx.source = "claude_transcript".into();
        same_src_run.upsert_attempt_usage(p1_tx);
        let same_second = extract(&same_src_run, NonZeroU32::new(2).unwrap(), temp.path());
        assert_eq!(same_second.source, "claude_transcript");
        assert_eq!(same_second.input_tokens, Some(50));
        assert_eq!(same_second.output_tokens, Some(5));
        assert_eq!(same_second.unknown_reason, None);
        // Once the new cost-state flushes, the entry upgrades to it with the cost delta.
        write_transcript(
            &profile,
            "sess-1",
            &[
                assistant("m1", "real/model", false, 80, 8, 0, 0),
                cost_state(100, 10, 1.25),
                assistant("m2", "real/model", false, 50, 5, 0, 0),
                cost_state(150, 15, 3.0),
            ],
        );
        let third = extract(&run, NonZeroU32::new(2).unwrap(), temp.path());
        assert_eq!(third.source, "claude_cost_state");
        assert_eq!(third.input_tokens, Some(50));
        assert_eq!(third.cost_usd, Some(1.75));
        assert_eq!(third.unknown_reason, None);
    }

    #[test]
    fn claude_attempt_two_records_cost_delta_and_fails_closed_without_baseline() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        write_transcript(
            &profile,
            "sess-1",
            &[json!({
                "type": "cost-state", "totalCostUSD": 3.0, "hasUnknownModelCost": false,
                "modelUsage": {"m": {"inputTokens": 200, "outputTokens": 30, "cacheReadInputTokens": 90, "cacheCreationInputTokens": 15}},
            })],
        );
        // $1.25 + $1.75 = $3.00 cumulative: attempt 2 records only its own $1.75.
        let mut run = make_run(claude_launched(&profile), 2, CREATED);
        run.upsert_attempt_usage(prior_entry(1, 100, 10, 40, 5, Some(1.25)));
        let usage = extract(&run, NonZeroU32::new(2).unwrap(), temp.path());
        assert_eq!(usage.cost_usd, Some(1.75));
        assert_eq!(usage.unknown_reason, None);
        // A prior attempt without a recorded cost leaves no baseline: omit the cost.
        let mut run = make_run(claude_launched(&profile), 2, CREATED);
        run.upsert_attempt_usage(prior_entry(1, 100, 10, 40, 5, None));
        let usage = extract(&run, NonZeroU32::new(2).unwrap(), temp.path());
        assert_eq!(usage.cost_usd, None);
        // A cumulative cost that moved backwards also omits the cost.
        let mut run = make_run(claude_launched(&profile), 2, CREATED);
        run.upsert_attempt_usage(prior_entry(1, 100, 10, 40, 5, Some(3.5)));
        let usage = extract(&run, NonZeroU32::new(2).unwrap(), temp.path());
        assert_eq!(usage.cost_usd, None);
    }

    #[test]
    fn codex_malformed_turn_completed_usage_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let native = codex_native();
        // A turn.completed with a null usage payload must not record zero tokens as complete.
        write_jsonl(&temp.path().join("events.jsonl"), &[json!({"type": "turn.completed", "usage": null})]);
        let usage = codex(&ctx(temp.path(), 1, &[], CREATED), Some(&native), home.path());
        assert_eq!(usage.source, "codex_events");
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("malformed_usage_stream"));
        // A malformed turn alongside a valid one keeps only the valid turn, marked partial.
        write_jsonl(
            &temp.path().join("events.jsonl"),
            &[
                json!({"type": "turn.completed", "usage": {"input_tokens": 100, "cached_input_tokens": 60, "cache_write_input_tokens": 30, "output_tokens": 10}}),
                json!({"type": "turn.completed", "usage": {"output_tokens": 5}}),
            ],
        );
        let usage = codex(&ctx(temp.path(), 1, &[], CREATED), Some(&native), home.path());
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.unknown_reason.as_deref(), Some("malformed_usage_stream"));
    }

    #[test]
    fn claude_malformed_model_usage_falls_back_or_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        // A cost-state with a null modelUsage falls back to the valid assistant messages.
        write_transcript(
            &profile,
            "sess-1",
            &[
                assistant("m1", "real/model", false, 18, 100, 1000, 50),
                json!({"type": "cost-state", "totalCostUSD": 1.5, "hasUnknownModelCost": false, "modelUsage": null}),
            ],
        );
        let usage = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "claude_transcript");
        assert_eq!(usage.input_tokens, Some(18 + 1000 + 50));
        assert_eq!(usage.unknown_reason, None);
        // Without any assistant fallback, a malformed cost-state fails closed instead of
        // recording a complete zero-token entry.
        write_transcript(
            &profile,
            "sess-1",
            &[json!({"type": "cost-state", "totalCostUSD": 1.5, "hasUnknownModelCost": false, "modelUsage": null})],
        );
        let usage = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "unavailable");
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("malformed_usage_stream"));
        // A model entry with a missing counter is malformed too.
        write_transcript(
            &profile,
            "sess-1",
            &[json!({
                "type": "cost-state", "totalCostUSD": 1.5, "hasUnknownModelCost": false,
                "modelUsage": {"m": {"outputTokens": 5}},
            })],
        );
        let usage = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.unknown_reason.as_deref(), Some("malformed_usage_stream"));
        assert_eq!(usage.input_tokens, None);
    }

    #[test]
    fn claude_null_assistant_usage_never_overwrites_valid_usage() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        write_transcript(
            &profile,
            "sess-1",
            &[
                assistant("m1", "real/model", false, 18, 100, 1000, 50),
                json!({"type": "assistant", "isSidechain": false, "message": {"id": "m1", "model": "real/model", "usage": null}}),
                json!({"type": "assistant", "isSidechain": false, "message": {"id": "m1", "model": "real/model", "usage": {"input_tokens": "lots"}}}),
            ],
        );
        let usage = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "claude_transcript");
        assert_eq!(usage.input_tokens, Some(18 + 1000 + 50));
        assert_eq!(usage.output_tokens, Some(100));
        assert_eq!(usage.unknown_reason, None);
    }

    #[test]
    fn malformed_jsonl_lines_mark_usage_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let native = codex_native();
        // A corrupt events file never finalizes its readable prefix as authoritative.
        fs::write(
            temp.path().join("events.jsonl"),
            "{\"type\": \"turn.completed\", \"usage\": {\"input_tokens\": 100, \"output_tokens\": 10}}\nnot json\n",
        )
        .unwrap();
        let usage = codex(&ctx(temp.path(), 1, &[], CREATED), Some(&native), home.path());
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.unknown_reason.as_deref(), Some("malformed_usage_stream"));
        // The same for a Claude transcript.
        let profile = temp.path().join("profile");
        let transcript = profile.join("projects").join("-repo").join("sess-1.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(
            &transcript,
            "{\"type\": \"assistant\", \"message\": {\"id\": \"m1\", \"model\": \"m\", \"usage\": {\"input_tokens\": 18, \"output_tokens\": 100, \"cache_read_input_tokens\": 1000, \"cache_creation_input_tokens\": 50}}}\n{broken\n",
        )
        .unwrap();
        let usage = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "claude_transcript");
        assert_eq!(usage.input_tokens, Some(18 + 1000 + 50));
        assert_eq!(usage.unknown_reason.as_deref(), Some("malformed_usage_stream"));
    }

    #[test]
    fn corrupt_line_is_reported_without_hiding_the_valid_records_after_it() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let native = codex_native();
        // A leading corrupt line must not hide the completed turn below it, so the lower bound
        // still reaches the entry that names the malformed stream.
        write_jsonl(
            &temp.path().join("events.jsonl"),
            &[
                json!({"type": "turn.completed", "usage": {"input_tokens": 100, "cached_input_tokens": 60, "output_tokens": 10}}),
                json!({"type": "turn.failed"}),
            ],
        );
        let path = temp.path().join("events.jsonl");
        let body = format!("not json\n{}", std::fs::read_to_string(&path).unwrap());
        std::fs::write(&path, body).unwrap();
        let usage = codex(&ctx(temp.path(), 1, &[], CREATED), Some(&native), home.path());
        assert_eq!(usage.source, "codex_events");
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.unknown_reason.as_deref(), Some("malformed_usage_stream"));
        // A mid-file corrupt line likewise keeps the Claude transcript entries after it.
        let profile = temp.path().join("profile");
        let transcript = profile.join("projects").join("-repo").join("sess-1.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(
            &transcript,
            format!(
                "{}\nnot json\n{}\n",
                json!({"type": "assistant", "message": {"id": "m1", "model": "m", "usage": {
                    "input_tokens": 18, "output_tokens": 100,
                    "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 50,
                }}}),
                json!({"type": "assistant", "message": {"id": "m2", "model": "m", "usage": {
                    "input_tokens": 2, "output_tokens": 1,
                    "cache_read_input_tokens": 0, "cache_creation_input_tokens": 0,
                }}}),
            ),
        )
        .unwrap();
        let usage = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "claude_transcript");
        assert_eq!(usage.input_tokens, Some(18 + 1000 + 50 + 2));
        assert_eq!(usage.unknown_reason.as_deref(), Some("malformed_usage_stream"));
    }

    #[test]
    fn codex_completed_turn_then_failed_falls_back_to_rollout() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let native = codex_native();
        write_jsonl(
            &temp.path().join("events.jsonl"),
            &[
                json!({"type": "turn.completed", "usage": {"input_tokens": 100, "cached_input_tokens": 60, "cache_write_input_tokens": 30, "output_tokens": 10}}),
                json!({"type": "turn.failed"}),
            ],
        );
        // With a rollout, the earlier turn.completed no longer suppresses the fallback.
        write_rollout(
            home.path(),
            CREATED,
            "t-1",
            &[
                json!({"type": "turn_context", "payload": {"model": "azure_ai/gpt-6.3-astra"}}),
                json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": {
                    "input_tokens": 250, "cached_input_tokens": 150, "cache_write_input_tokens": 45, "output_tokens": 25,
                }}}}),
            ],
        );
        let usage = codex(&ctx(temp.path(), 1, &[], CREATED), Some(&native), home.path());
        assert_eq!(usage.source, "codex_rollout");
        assert_eq!(usage.input_tokens, Some(250));
        assert_eq!(usage.unknown_reason, None);
        // Without a rollout, the valid turn is kept only as an explicitly partial lower bound.
        let home = tempfile::tempdir().unwrap();
        let usage = codex(&ctx(temp.path(), 1, &[], CREATED), Some(&native), home.path());
        assert_eq!(usage.source, "codex_events");
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.unknown_reason.as_deref(), Some("incomplete_codex_stream"));
    }

    #[test]
    fn codex_rollout_resume_without_new_token_count_is_unknown() {
        let temp = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let native = codex_native();
        let prior = [prior_entry(1, 100, 10, 60, 30, None)];
        // The resume died before any new token count: the rollout still shows attempt 1's total.
        write_rollout(
            home.path(),
            CREATED,
            "t-1",
            &[json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": {
                "input_tokens": 100, "cached_input_tokens": 60, "cache_write_input_tokens": 30, "output_tokens": 10,
            }}}})],
        );
        let usage = codex(&ctx(temp.path(), 2, &prior, CREATED), Some(&native), home.path());
        assert_eq!(usage.source, "codex_rollout");
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("no_attempt_usage_in_rollout"));
        // No new turn_context either: the earlier attempt's model is not attributed.
        assert_eq!(usage.effective_model, None);
        // A new turn_context beyond the prior attempts belongs to this attempt and may set the model.
        write_rollout(
            home.path(),
            CREATED,
            "t-1",
            &[
                json!({"type": "turn_context", "payload": {"model": "old/model"}}),
                json!({"type": "turn_context", "payload": {"model": "new/model"}}),
                json!({"type": "event_msg", "payload": {"type": "token_count", "info": {"total_token_usage": {
                    "input_tokens": 100, "cached_input_tokens": 60, "cache_write_input_tokens": 30, "output_tokens": 10,
                }}}}),
            ],
        );
        let usage = codex(&ctx(temp.path(), 2, &prior, CREATED), Some(&native), home.path());
        assert_eq!(usage.unknown_reason.as_deref(), Some("no_attempt_usage_in_rollout"));
        assert_eq!(usage.effective_model.as_deref(), Some("new/model"));
    }

    #[test]
    fn delta_rejects_cache_counters_exceeding_input() {
        // The Astra table: componentwise monotonic, but the delta reports 30 cached of 10 input.
        let prior = [prior_entry(1, 100, 10, 20, 0, None)];
        let c = ctx(Path::new("."), 2, &prior, CREATED);
        let cumulative = Totals { input: 110, output: 15, cache_read: 50, cache_write: 0 };
        assert_eq!(c.delta(cumulative), Err("inconsistent_usage_totals"));
        // A prior attempt marked partial is never an exact baseline.
        let mut partial = prior_entry(1, 100, 10, 20, 0, None);
        partial.unknown_reason = Some("partial_checkpoint_only".into());
        let prior = [partial];
        let c = ctx(Path::new("."), 2, &prior, CREATED);
        let cumulative = Totals { input: 110, output: 15, cache_read: 20, cache_write: 0 };
        assert_eq!(c.delta(cumulative), Err("missing_prior_attempt_baseline"));
    }

    #[test]
    fn vibe_export_with_subagents_marks_excludes_subagent_usage() {
        let temp = tempfile::tempdir().unwrap();
        let mut export = finished_export();
        export["subagents"] =
            json!([{"session_id": "sub-1", "usage": {"input_tokens": 50000, "output_tokens": 100}, "cost_usd": 1.5}]);
        write_vibe_export(temp.path(), "", export);
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "vibe_export");
        // Root counters and cost are kept, but the entry is never marked complete.
        assert_eq!(usage.input_tokens, Some(692309));
        assert_eq!(usage.cost_usd, Some(2.987676));
        assert_eq!(usage.unknown_reason.as_deref(), Some("excludes_subagent_usage"));
        // An empty subagents list leaves the entry complete.
        let mut export = finished_export();
        export["subagents"] = json!([]);
        write_vibe_export(temp.path(), "", export);
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.unknown_reason, None);
    }

    #[test]
    fn vibe_export_cache_counters_exceeding_input_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        write_vibe_export(
            temp.path(),
            "",
            json!({
                "outcome": "finished",
                "usage": {"input_tokens": 10, "output_tokens": 5, "cached_input_tokens": 30},
                "cost_usd": 0.0, "config": null,
            }),
        );
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("inconsistent_usage_totals"));
        // Even when output_tokens is missing, inconsistent cache>input counters are cleared.
        write_vibe_export(
            temp.path(),
            "",
            json!({
                "outcome": "finished",
                "usage": {"input_tokens": 10, "output_tokens": null, "cached_input_tokens": 30},
                "cost_usd": 0.0, "config": null,
            }),
        );
        let partial = extract(&make_run(vibe_launched(), 1, CREATED), ONE, temp.path());
        assert_eq!(partial.input_tokens, None);
        assert_eq!(partial.cache_read_tokens, None);
        assert_eq!(partial.unknown_reason.as_deref(), Some("inconsistent_usage_totals"));
    }

    #[test]
    fn claude_distinct_malformed_assistant_marks_transcript_partial() {
        let temp = tempfile::tempdir().unwrap();
        let profile = temp.path().join("profile");
        write_transcript(
            &profile,
            "sess-1",
            &[
                assistant("m1", "real/model", false, 100, 10, 0, 0),
                json!({"type": "assistant", "message": {"id": "m2", "usage": null}}),
            ],
        );
        let usage = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage.source, "claude_transcript");
        assert_eq!(usage.unknown_reason.as_deref(), Some("malformed_usage_stream"));
        // Same when a distinct assistant after cost-state omits the usage field completely.
        write_transcript(
            &profile,
            "sess-1",
            &[
                assistant("m1", "real/model", false, 80, 8, 0, 0),
                json!({"type": "cost-state", "totalCostUSD": 1.0, "hasUnknownModelCost": false,
                    "modelUsage": {"a": {"inputTokens": 100, "outputTokens": 10}}}),
                json!({"type": "assistant", "message": {"id": "m2", "model": "real/model"}}),
            ],
        );
        let usage2 = extract(&make_run(claude_launched(&profile), 1, CREATED), ONE, temp.path());
        assert_eq!(usage2.source, "claude_transcript");
        assert_eq!(usage2.unknown_reason.as_deref(), Some("malformed_usage_stream"));
    }

    #[test]
    fn codex_rollout_below_completed_turn_lower_bound_keeps_partial_lower_bound() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("run");
        let home = temp.path().join("codex");
        fs::create_dir_all(&dir).unwrap();
        write_jsonl(
            &dir.join("events.jsonl"),
            &[
                json!({"type": "turn.completed", "usage": {"input_tokens": 10, "cached_input_tokens": 30, "output_tokens": 2}}),
                json!({"type": "turn.completed", "usage": {"input_tokens": 100, "output_tokens": 10}}),
                json!({"type": "turn.failed"}),
            ],
        );
        write_rollout(
            &home,
            CREATED,
            "t-1",
            &[
                json!({"type": "turn_context", "payload": {"model": "azure_ai/gpt-6.3-astra"}}),
                json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                    "total_token_usage": {"input_tokens": 60, "output_tokens": 6}
                }}}),
            ],
        );
        let native = codex_native();
        let usage = codex(&ctx(&dir, 1, &[], CREATED), Some(&native), &home);
        assert_eq!(usage.source, "codex_events");
        assert_eq!(usage.input_tokens, Some(100));
        assert_eq!(usage.output_tokens, Some(10));
        assert_eq!(usage.unknown_reason.as_deref(), Some("inconsistent_usage_totals"));
        // Also on a resumed attempt with a zero-delta rollout after a valid completed turn.
        write_jsonl(
            &dir.join("events2.jsonl"),
            &[
                json!({"type": "turn.completed", "usage": {"input_tokens": 50, "output_tokens": 5}}),
                json!({"type": "turn.failed"}),
            ],
        );
        write_rollout(
            &home,
            CREATED,
            "t-1",
            &[
                json!({"type": "turn_context", "payload": {"model": "azure_ai/gpt-6.3-astra"}}),
                json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                    "total_token_usage": {"input_tokens": 100, "output_tokens": 10}
                }}}),
            ],
        );
        let prior = [prior_entry(1, 100, 10, 0, 0, None)];
        let resumed = codex(&ctx(&dir, 2, &prior, CREATED), Some(&native), &home);
        assert_eq!(resumed.source, "codex_events");
        assert_eq!(resumed.input_tokens, Some(50));
        assert_eq!(resumed.output_tokens, Some(5));
        assert_eq!(resumed.unknown_reason.as_deref(), Some("incomplete_codex_stream"));
    }

    fn write_unified(save_dir: &Path, session_id: &str, meta: Option<Value>, events: &[Value]) {
        let dir = save_dir.join("unified").join(session_id);
        fs::create_dir_all(dir.join("target")).unwrap();
        if let Some(meta) = meta {
            fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
        }
        if !events.is_empty() {
            write_jsonl(&dir.join("target/session.events.0.jsonl"), events);
        }
    }

    fn session_usage_updated(turn_id: &str, input: u64, output: u64, cached: u64) -> Value {
        json!({
            "payload": {"type": "session_usage_updated", "turn": {"id": turn_id,
                "usage": {"inputTokens": input, "outputTokens": output, "cachedInputTokens": cached}}},
        })
    }

    fn terminated_export() -> Value {
        json!({"outcome": "terminated", "stop_reason": "interrupted", "error": null, "usage": null, "cost_usd": null, "config": null})
    }

    #[test]
    fn vibe_stopped_usage_reads_the_attempt_turn_event_from_the_unified_store() {
        let temp = tempfile::tempdir().unwrap();
        let save_dir = temp.path().join("sessions");
        write_unified(
            &save_dir,
            "s-1",
            Some(json!({"child_sessions": [], "config": {"model_name": "provider/observed"},
                "token_usage": {"input_tokens": 999, "output_tokens": 999, "cached_input_tokens": 0}})),
            &[session_usage_updated("turn-1", 100, 10, 60), session_usage_updated("turn-2", 250, 25, 200)],
        );
        let dir = temp.path().join("run");
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("vibe-session-save-dir"), save_dir.display().to_string()).unwrap();
        fs::write(dir.join("events.jsonl"), json!({"turnId": "turn-2"}).to_string() + "\n").unwrap();
        write_vibe_export(&dir, "", terminated_export());
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, &dir);
        assert_eq!(usage.source, "vibe_session_events");
        assert_eq!(usage.input_tokens, Some(250));
        assert_eq!(usage.output_tokens, Some(25));
        assert_eq!(usage.cache_read_tokens, Some(200));
        assert_eq!(usage.effective_model.as_deref(), Some("provider/observed"));
        assert_eq!(usage.cost_usd, None);
        assert_eq!(usage.unknown_reason, None);
    }

    #[test]
    fn vibe_stopped_usage_meta_fallback_deltas_cumulative_totals_and_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let save_dir = temp.path().join("sessions");
        write_unified(
            &save_dir,
            "s-1",
            Some(
                json!({"child_sessions": [], "token_usage": {"input_tokens": 250, "output_tokens": 25, "cached_input_tokens": 200}}),
            ),
            &[],
        );
        let dir = temp.path().join("run");
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("vibe-session-save-dir"), save_dir.display().to_string()).unwrap();
        write_vibe_export(&dir, "", terminated_export());
        // Attempt 1 keeps the cumulative meta total.
        let first = extract(&make_run(vibe_launched(), 1, CREATED), ONE, &dir);
        assert_eq!(first.source, "vibe_session_meta");
        assert_eq!(first.input_tokens, Some(250));
        assert_eq!(first.unknown_reason, None);
        // Attempt 2 reads its own suffixed export and subtracts the clean prior baseline.
        write_vibe_export(&dir, "2", terminated_export());
        fs::write(dir.join("events2.jsonl"), json!({"type": "message"}).to_string() + "\n").unwrap();
        // With no prior entry recorded, attempt 2 fails closed instead of charging cumulative totals.
        let second = extract(&make_run(vibe_launched(), 2, CREATED), NonZeroU32::new(2).unwrap(), &dir);
        assert_eq!(second.source, "vibe_session_meta");
        assert_eq!(second.unknown_reason.as_deref(), Some("missing_prior_attempt_baseline"));
        let mut run = make_run(vibe_launched(), 2, CREATED);
        run.upsert_attempt_usage(prior_entry(1, 100, 10, 60, 0, None));
        let second = extract(&run, NonZeroU32::new(2).unwrap(), &dir);
        assert_eq!(second.source, "vibe_session_meta");
        assert_eq!(second.input_tokens, Some(150));
        assert_eq!(second.output_tokens, Some(15));
        assert_eq!(second.cache_read_tokens, Some(140));
        assert_eq!(second.unknown_reason, None);
    }

    #[test]
    fn vibe_unified_usage_marks_child_sessions_and_missing_export_partial() {
        let temp = tempfile::tempdir().unwrap();
        let save_dir = temp.path().join("sessions");
        write_unified(
            &save_dir,
            "s-1",
            Some(
                json!({"child_sessions": ["sub-1"], "token_usage": {"input_tokens": 250, "output_tokens": 25, "cached_input_tokens": 200}}),
            ),
            &[],
        );
        let dir = temp.path().join("run");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("vibe-session-save-dir"), save_dir.display().to_string()).unwrap();
        // Missing export (hard kill): partial_session_meta wins unless children are present.
        let killed = extract(&make_run(vibe_launched(), 1, CREATED), ONE, &dir);
        assert_eq!(killed.source, "vibe_session_meta");
        assert_eq!(killed.unknown_reason.as_deref(), Some("excludes_subagent_usage"));
        // A clean terminated export still marks excludes_subagent_usage; without children it stays clean.
        let mut meta = json!({"child_sessions": [], "token_usage": {"input_tokens": 250, "output_tokens": 25, "cached_input_tokens": 200}});
        fs::write(save_dir.join("unified/s-1/meta.json"), meta.to_string()).unwrap();
        write_vibe_export(&dir, "", terminated_export());
        let clean = extract(&make_run(vibe_launched(), 1, CREATED), ONE, &dir);
        assert_eq!(clean.unknown_reason, None);
        meta["child_sessions"] = json!(["sub-1"]);
        fs::write(save_dir.join("unified/s-1/meta.json"), meta.to_string()).unwrap();
        let with_children = extract(&make_run(vibe_launched(), 1, CREATED), ONE, &dir);
        assert_eq!(with_children.unknown_reason.as_deref(), Some("excludes_subagent_usage"));
    }

    #[test]
    fn vibe_export_finished_attempt_is_a_baseline_for_a_later_meta_delta() {
        let temp = tempfile::tempdir().unwrap();
        let save_dir = temp.path().join("sessions");
        write_unified(
            &save_dir,
            "s-1",
            Some(
                json!({"child_sessions": [], "token_usage": {"input_tokens": 400, "output_tokens": 45, "cached_input_tokens": 300}}),
            ),
            &[],
        );
        let dir = temp.path().join("run");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("vibe-session-save-dir"), save_dir.display().to_string()).unwrap();
        write_vibe_export(&dir, "2", terminated_export());
        let mut prior = prior_entry(1, 100, 10, 60, 0, None);
        prior.source = "vibe_export".into();
        prior.cache_write_tokens = None;
        let run = {
            let mut run = make_run(vibe_launched(), 2, CREATED);
            run.upsert_attempt_usage(prior);
            run
        };
        let usage = extract(&run, NonZeroU32::new(2).unwrap(), &dir);
        assert_eq!(usage.source, "vibe_session_meta");
        assert_eq!(usage.input_tokens, Some(300));
        assert_eq!(usage.output_tokens, Some(35));
        assert_eq!(usage.cache_read_tokens, Some(240));
        assert_eq!(usage.unknown_reason, None);
        // A Claude/Codex prior entry with no cache-write counter is not a clean baseline.
        for source in ["claude_cost_state", "codex_rollout"] {
            let mut prior = prior_entry(1, 100, 10, 60, 0, None);
            prior.source = source.into();
            prior.cache_write_tokens = None;
            let mut run = make_run(vibe_launched(), 2, CREATED);
            run.upsert_attempt_usage(prior);
            let usage = extract(&run, NonZeroU32::new(2).unwrap(), &dir);
            assert_eq!(usage.unknown_reason.as_deref(), Some("missing_prior_attempt_baseline"), "{source}");
        }
    }

    #[test]
    fn vibe_turn_selection_picks_the_wanted_turn_among_later_updates() {
        let temp = tempfile::tempdir().unwrap();
        let save_dir = temp.path().join("sessions");
        let dir = temp.path().join("run");
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("vibe-session-save-dir"), save_dir.display().to_string()).unwrap();
        write_vibe_export(&dir, "", terminated_export());
        // Three turns, the wanted one in the middle and updated twice: its own last update wins,
        // never the later turn and never the different session aggregate in `meta.json`.
        write_unified(
            &save_dir,
            "s-1",
            Some(
                json!({"child_sessions": [], "token_usage": {"input_tokens": 9000, "output_tokens": 900, "cached_input_tokens": 0}}),
            ),
            &[
                session_usage_updated("turn-1", 100, 10, 60),
                session_usage_updated("turn-2", 250, 25, 200),
                session_usage_updated("turn-3", 700, 70, 600),
                session_usage_updated("turn-2", 300, 30, 240),
            ],
        );
        fs::write(dir.join("events.jsonl"), "{\"turnId\":\"turn-2\"}\n").unwrap();
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, &dir);
        assert_eq!(usage.source, "vibe_session_events");
        assert_eq!(usage.input_tokens, Some(300));
        assert_eq!(usage.output_tokens, Some(30));
        assert_eq!(usage.cache_read_tokens, Some(240));
        assert_eq!(usage.unknown_reason, None);
    }

    #[test]
    fn vibe_corrupt_jsonl_or_missing_turn_usage_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let save_dir = temp.path().join("sessions");
        let dir = temp.path().join("run");
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("vibe-session-save-dir"), save_dir.display().to_string()).unwrap();
        write_vibe_export(&dir, "", terminated_export());
        // A trailing corrupt event in the attempt's own stream fails the turn id closed.
        write_unified(
            &save_dir,
            "s-1",
            Some(
                json!({"child_sessions": [], "token_usage": {"input_tokens": 250, "output_tokens": 25, "cached_input_tokens": 200}}),
            ),
            &[session_usage_updated("turn-2", 250, 25, 200)],
        );
        fs::write(dir.join("events.jsonl"), "{\"turnId\":\"turn-2\"}\nnot json\n").unwrap();
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, &dir);
        assert_eq!(usage.source, "vibe_session_events");
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("malformed_usage_stream"));
        // A matching update without `payload.turn.usage` never keeps the earlier cumulative count.
        fs::write(dir.join("events.jsonl"), "{\"turnId\":\"turn-2\"}\n").unwrap();
        write_unified(
            &save_dir,
            "s-1",
            Some(
                json!({"child_sessions": [], "token_usage": {"input_tokens": 250, "output_tokens": 25, "cached_input_tokens": 200}}),
            ),
            &[
                session_usage_updated("turn-2", 150, 15, 100),
                json!({"payload": {"type": "session_usage_updated", "turn": {"id": "turn-2"}}}),
            ],
        );
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, &dir);
        assert_eq!(usage.source, "vibe_session_events");
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("malformed_usage_stream"));
    }

    #[test]
    fn vibe_meta_only_store_without_target_and_numeric_event_sort() {
        let temp = tempfile::tempdir().unwrap();
        let save_dir = temp.path().join("sessions");
        let session = save_dir.join("unified/s-1");
        fs::create_dir_all(&session).unwrap();
        fs::write(
            session.join("meta.json"),
            json!({"child_sessions": [], "token_usage": {"input_tokens": 250, "output_tokens": 25, "cached_input_tokens": 200}})
                .to_string(),
        )
        .unwrap();
        let dir = temp.path().join("run");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("vibe-session-save-dir"), save_dir.display().to_string()).unwrap();
        write_vibe_export(&dir, "", terminated_export());
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, &dir);
        assert_eq!(usage.source, "vibe_session_meta");
        assert_eq!(usage.input_tokens, Some(250));
        // `.10.jsonl` sorts after `.9.jsonl`, so the highest update wins.
        write_jsonl(&session.join("target/session.events.9.jsonl"), &[session_usage_updated("turn-2", 111, 11, 100)]);
        write_jsonl(&session.join("target/session.events.10.jsonl"), &[session_usage_updated("turn-2", 222, 22, 150)]);
        fs::write(dir.join("events.jsonl"), "{\"turnId\":\"turn-2\"}\n").unwrap();
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, &dir);
        assert_eq!(usage.source, "vibe_session_events");
        assert_eq!(usage.input_tokens, Some(222));
        assert_eq!(usage.output_tokens, Some(22));
        assert_eq!(usage.cache_read_tokens, Some(150));
    }

    #[test]
    fn vibe_session_meta_zero_delta_attempt_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let save_dir = temp.path().join("sessions");
        write_unified(
            &save_dir,
            "s-1",
            Some(
                json!({"child_sessions": [], "token_usage": {"input_tokens": 400, "output_tokens": 45, "cached_input_tokens": 300}}),
            ),
            &[],
        );
        let dir = temp.path().join("run");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("vibe-session-save-dir"), save_dir.display().to_string()).unwrap();
        write_vibe_export(&dir, "2", terminated_export());
        let mut prior = prior_entry(1, 400, 45, 300, 0, None);
        prior.source = "vibe_export".into();
        prior.cache_write_tokens = None;
        let mut run = make_run(vibe_launched(), 2, CREATED);
        run.upsert_attempt_usage(prior);
        let usage = extract(&run, NonZeroU32::new(2).unwrap(), &dir);
        assert_eq!(usage.source, "vibe_export");
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("export_usage_null"));
    }

    #[test]
    fn vibe_usage_error_export_never_pulls_prior_session_tokens() {
        let temp = tempfile::tempdir().unwrap();
        let save_dir = temp.path().join("sessions");
        write_unified(
            &save_dir,
            "s-1",
            Some(
                json!({"child_sessions": [], "token_usage": {"input_tokens": 999, "output_tokens": 99, "cached_input_tokens": 0}}),
            ),
            &[session_usage_updated("turn-2", 999, 99, 0)],
        );
        let dir = temp.path().join("run");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("vibe-session-save-dir"), save_dir.display().to_string()).unwrap();
        fs::write(dir.join("events.jsonl"), "{\"turnId\":\"turn-2\"}\n").unwrap();
        write_vibe_export(
            &dir,
            "",
            json!({"outcome": "usage_error", "usage": null, "cost_usd": null, "config": null,
                "error": {"message": "price limit reached"}}),
        );
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, &dir);
        assert_eq!(usage.source, "vibe_export");
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.output_tokens, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("export_usage_null"));
    }

    #[test]
    fn vibe_missing_unified_usage_preserves_the_export_effective_model() {
        let temp = tempfile::tempdir().unwrap();
        let save_dir = temp.path().join("sessions");
        let session = save_dir.join("unified/s-1");
        fs::create_dir_all(session.join("target")).unwrap();
        fs::write(session.join("meta.json"), json!({"child_sessions": []}).to_string()).unwrap();
        let dir = temp.path().join("run");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("vibe-session-save-dir"), save_dir.display().to_string()).unwrap();
        // The export names a model but carries no usage; the store answers Missing, so the
        // export's own effective_model must survive.
        let export = json!({"outcome": "terminated", "stop_reason": "interrupted", "usage": null, "cost_usd": null,
            "config": {"active_model": "alias", "models": {"alias": {"name": "provider/export-model"}}}});
        write_vibe_export(&dir, "", export);
        let usage = extract(&make_run(vibe_launched(), 1, CREATED), ONE, &dir);
        assert_eq!(usage.source, "vibe_export");
        assert_eq!(usage.unknown_reason.as_deref(), Some("export_usage_null"));
        assert_eq!(usage.effective_model.as_deref(), Some("provider/export-model"));
    }

    #[test]
    fn vibe_invalid_session_id_is_never_joined_into_a_path() {
        assert_eq!(valid_session_id("abc-123_XYZ"), Some("abc-123_XYZ"));
        for bad in ["", "../escape", "a/b", "a\\b", ".."] {
            assert_eq!(valid_session_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn codex_per_turn_inconsistent_cache_fails_closed_even_when_sum_looks_valid() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("run");
        let home = temp.path().join("codex");
        fs::create_dir_all(&dir).unwrap();
        write_jsonl(
            &dir.join("events.jsonl"),
            &[
                json!({"type": "turn.completed", "usage": {"input_tokens": 10, "cached_input_tokens": 30, "output_tokens": 2}}),
                json!({"type": "turn.completed", "usage": {"input_tokens": 100, "cached_input_tokens": 0, "output_tokens": 5}}),
            ],
        );
        let native = codex_native();
        let usage = codex(&ctx(&dir, 1, &[], CREATED), Some(&native), &home);
        assert_eq!(usage.input_tokens, None);
        assert_eq!(usage.unknown_reason.as_deref(), Some("inconsistent_usage_totals"));
    }
}
