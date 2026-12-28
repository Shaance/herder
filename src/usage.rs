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
    if !matches!(state, State::Finished | State::Failed | State::Stopped) {
        return;
    }
    if matches!(run.launch, Launch::Starting { .. } | Launch::Accepted { .. } | Launch::PendingResume { .. }) {
        return;
    }
    let attempt = run.launch_attempt();
    if let Some(existing) = run.attempt_usage(attempt)
        && existing.unknown_reason.is_none()
        && existing.source != "claude_transcript"
    {
        // Final already; only partial entries and the Claude transcript tier may upgrade in place.
        return;
    }
    let usage = extract(run, attempt, dir);
    if run.attempt_usage(attempt) == Some(&usage) {
        return;
    }
    run.upsert_attempt_usage(usage);
    if let ObservationStore::Write(locked) = store {
        let _ = locked.save(run);
    }
}

fn extract(run: &Run, attempt: NonZeroU32, dir: &Path) -> AttemptUsage {
    let (executor, native) = match &run.launch {
        Launch::Launched { native, .. } => (native.target().executor(), Some(native)),
        Launch::Failed { target, .. } => (target.executor(), None),
        _ => unreachable!("maybe_record skips unsettled launches"),
    };
    let prior: Vec<AttemptUsage> = run.attempt_usage.iter().filter(|usage| usage.attempt < attempt).cloned().collect();
    let ctx = Ctx {
        attempt,
        suffix: if attempt.get() == 1 { String::new() } else { attempt.to_string() },
        dir,
        prior: &prior,
        created_at: &run.created_at,
    };
    match executor {
        Executor::Vibe => vibe(&ctx),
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
        let mut usage = self.base("unavailable");
        usage.unknown_reason = Some(reason.to_owned());
        usage
    }

    /// Per-attempt delta from a cumulative total: attempt 1 keeps it, later attempts subtract
    /// prior recorded totals; None when a prior is unrecorded or totals moved backwards.
    fn delta(&self, cumulative: Totals) -> Option<Totals> {
        if self.attempt.get() == 1 {
            return Some(cumulative);
        }
        let mut baseline = Totals::default();
        for number in 1..self.attempt.get() {
            let prior = self.prior.iter().find(|usage| usage.attempt.get() == number)?;
            baseline.input += prior.input_tokens?;
            baseline.output += prior.output_tokens?;
            baseline.cache_read += prior.cache_read_tokens?;
            baseline.cache_write += prior.cache_write_tokens?;
        }
        (cumulative.input >= baseline.input
            && cumulative.output >= baseline.output
            && cumulative.cache_read >= baseline.cache_read
            && cumulative.cache_write >= baseline.cache_write)
            .then(|| Totals {
                input: cumulative.input - baseline.input,
                output: cumulative.output - baseline.output,
                cache_read: cumulative.cache_read - baseline.cache_read,
                cache_write: cumulative.cache_write - baseline.cache_write,
            })
    }
}

/// Token totals with the shared invariant: input is TOTAL input (cache reads and writes included).
#[derive(Clone, Copy, Default)]
struct Totals {
    input: u64,
    output: u64,
    cache_read: u64,
    cache_write: u64,
}

impl Totals {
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

/// Call `f` for each well-formed JSON line; false when the file cannot be read at all.
fn for_each_jsonl(path: &Path, mut f: impl FnMut(Value)) -> bool {
    let Ok(file) = fs::File::open(path) else { return false };
    for line in std::io::BufReader::new(file).lines() {
        let Ok(line) = line else { return false };
        if let Ok(value) = serde_json::from_str(&line) {
            f(value);
        }
    }
    true
}

fn clean_cost(cost: Option<f64>) -> Option<f64> {
    cost.filter(|cost| cost.is_finite() && *cost >= 0.0)
}

fn text<'a>(value: &'a Value, pointer: &str) -> Option<&'a str> {
    value.pointer(pointer)?.as_str()
}

fn count(value: &Value, key: &str) -> u64 {
    value.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn vibe(ctx: &Ctx) -> AttemptUsage {
    let export = ctx.dir.join(format!("out{}/export.json", ctx.suffix));
    if let Some(json) = read_json(&export) {
        let mut usage = ctx.base("vibe_export");
        if let Some(reported) = json.get("usage").filter(|usage| !usage.is_null()) {
            usage.input_tokens = reported.get("input_tokens").and_then(Value::as_u64);
            usage.output_tokens = reported.get("output_tokens").and_then(Value::as_u64);
            usage.cache_read_tokens = reported.get("cached_input_tokens").and_then(Value::as_u64);
        }
        usage.cost_usd = clean_cost(json.get("cost_usd").and_then(Value::as_f64));
        // The canonical upstream model id, falling back to the Vibe alias; never run.model.
        usage.effective_model = json.get("config").filter(|config| !config.is_null()).and_then(|config| {
            let active = config.get("active_model").and_then(Value::as_str);
            active
                .and_then(|alias| config.get("models")?.get(alias)?.get("name")?.as_str())
                .or(active)
                .map(str::to_owned)
        });
        if usage.input_tokens.is_none() || usage.output_tokens.is_none() {
            usage.unknown_reason = Some("export_usage_null".into());
        }
        return usage;
    }
    // Hard kill before export: recover partial tokens from the session checkpoint.
    if let Some(committed) = vibe_checkpoint(ctx) {
        let mut usage = ctx.base("vibe_checkpoint");
        usage.input_tokens = committed.get("input_tokens").and_then(Value::as_u64);
        usage.output_tokens = committed.get("output_tokens").and_then(Value::as_u64);
        usage.cache_read_tokens = committed.get("cached_input_tokens").and_then(Value::as_u64);
        usage.unknown_reason = Some("partial_checkpoint_only".into());
        return usage;
    }
    ctx.unavailable("missing_export_json")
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
    let mut turns = Totals::default();
    let mut completed = 0u32;
    for_each_jsonl(&ctx.dir.join(format!("events{}.jsonl", ctx.suffix)), |event| {
        if text(&event, "/type") == Some("turn.completed")
            && let Some(usage) = event.get("usage")
        {
            completed += 1;
            turns.input += count(usage, "input_tokens");
            turns.output += count(usage, "output_tokens");
            turns.cache_read += count(usage, "cached_input_tokens");
            turns.cache_write += count(usage, "cache_write_input_tokens");
        }
    });
    if completed > 0 {
        // Each resume writes a fresh events file, so turn.completed sums are per-attempt already.
        let mut usage = ctx.base("codex_events");
        turns.apply(&mut usage);
        usage.effective_model = rollout.and_then(|rollout| rollout.model);
        return usage;
    }
    // Killed, stopped or failed: the rollout's cumulative token_count is the only usage left.
    if let Some(rollout) = rollout {
        let mut usage = ctx.base("codex_rollout");
        usage.effective_model = rollout.model;
        let Some(total) = rollout.total.as_ref().and_then(codex_total) else {
            usage.unknown_reason = Some("no_token_count_in_rollout".into());
            return usage;
        };
        match ctx.delta(total) {
            Some(delta) => delta.apply(&mut usage),
            None => usage.unknown_reason = Some("missing_prior_attempt_baseline".into()),
        }
        return usage;
    }
    ctx.unavailable("no_turn_completed_or_rollout")
}

fn codex_total(value: &Value) -> Option<Totals> {
    Some(Totals {
        input: value.get("input_tokens")?.as_u64()?,
        output: value.get("output_tokens")?.as_u64()?,
        cache_read: count(value, "cached_input_tokens"),
        cache_write: count(value, "cache_write_input_tokens"),
    })
}

struct Rollout {
    model: Option<String>,
    total: Option<Value>,
}

fn codex_rollout(ctx: &Ctx, thread_id: &str, home: &Path) -> Option<Rollout> {
    let path = find_rollout(&home.join("sessions"), thread_id, ctx.created_at)?;
    let mut rollout = Rollout { model: None, total: None };
    for_each_jsonl(&path, |event| match text(&event, "/type") {
        Some("turn_context") => {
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
    });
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
    let mut assistants: BTreeMap<String, Value> = BTreeMap::new();
    let mut model: Option<String> = None;
    for_each_jsonl(&transcript, |event| match text(&event, "/type") {
        Some("cost-state") => cost_state = Some(event),
        Some("assistant") => {
            // One line per content block repeats the same message id; keep the last per id.
            if let Some(id) = text(&event, "/message/id")
                && let Some(usage) = event.pointer("/message/usage")
            {
                assistants.insert(id.to_owned(), usage.clone());
            }
            if event.get("isSidechain").and_then(Value::as_bool) != Some(true)
                && let Some(observed) = text(&event, "/message/model")
            {
                model = Some(observed.to_owned());
            }
        }
        _ => {}
    });
    if cost_state.is_none() && assistants.is_empty() {
        return ctx.unavailable("no_usage_in_transcript");
    }
    let mut dominant: Option<(u64, String)> = None;
    let (source, totals, cost) = if let Some(state) = &cost_state {
        let mut totals = Totals::default();
        if let Some(models) = state.get("modelUsage").and_then(Value::as_object) {
            for (name, usage) in models {
                let input = count(usage, "inputTokens");
                let output = count(usage, "outputTokens");
                let read = count(usage, "cacheReadInputTokens");
                let write = count(usage, "cacheCreationInputTokens");
                // Anthropic reports uncached input only; normalize to total input tokens.
                totals.input += input + read + write;
                totals.output += output;
                totals.cache_read += read;
                totals.cache_write += write;
                if dominant.as_ref().is_none_or(|(best, _)| input + output > *best) {
                    dominant = Some((input + output, name.clone()));
                }
            }
        }
        let cost = (state.get("hasUnknownModelCost").and_then(Value::as_bool) != Some(true))
            .then(|| clean_cost(state.get("totalCostUSD").and_then(Value::as_f64)))
            .flatten();
        ("claude_cost_state", totals, cost)
    } else {
        let mut totals = Totals::default();
        for usage in assistants.values() {
            let input = count(usage, "input_tokens");
            let read = count(usage, "cache_read_input_tokens");
            let write = count(usage, "cache_creation_input_tokens");
            totals.input += input + read + write;
            totals.output += count(usage, "output_tokens");
            totals.cache_read += read;
            totals.cache_write += write;
        }
        ("claude_transcript", totals, None)
    };
    let mut usage = ctx.base(source);
    usage.cost_usd = cost;
    // The last main-thread assistant model catches gateway rewrites; dominant cost-state model is the fallback.
    usage.effective_model = model.or_else(|| dominant.map(|(_, name)| name));
    match ctx.delta(totals) {
        Some(delta) => delta.apply(&mut usage),
        None => usage.unknown_reason = Some("missing_prior_attempt_baseline".into()),
    }
    usage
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

    fn prior_entry(attempt: u32, input: u64, output: u64, read: u64, write: u64) -> AttemptUsage {
        AttemptUsage {
            attempt: NonZeroU32::new(attempt).unwrap(),
            effective_model: None,
            input_tokens: Some(input),
            output_tokens: Some(output),
            cache_read_tokens: Some(read),
            cache_write_tokens: Some(write),
            cost_usd: None,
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
        let prior = [prior_entry(1, 100, 10, 60, 30)];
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
        run.upsert_attempt_usage(prior_entry(1, 100, 10, 40, 5));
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
}
