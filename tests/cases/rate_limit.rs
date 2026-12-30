use super::*;
use std::time::{SystemTime, UNIX_EPOCH};

/// A UTC stamp `offset_seconds` from now in the shape the provider reports.
fn stamp(offset_seconds: i64) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
    let at = time::OffsetDateTime::from_unix_timestamp(now + offset_seconds).unwrap();
    let (year, month, day) = (at.year(), u8::from(at.month()), at.day());
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC", at.hour(), at.minute(), at.second())
}

fn observe(f: &Fixture, id: &str) -> Value {
    let status = f.call(&["status", id], 0);
    status["data"]["observation"].clone()
}

/// A failed run whose `out/export.json` carries `message` as its error.
fn failed_with_export(f: &Fixture, message: &str) -> String {
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(dir.join("out/export.json"), json!({"outcome": "error", "error": {"message": message}}).to_string())
        .unwrap();
    f.status("exited", "FAILED");
    id
}

#[test]
fn rate_limited_is_set_from_a_429_export_with_a_bounded_retry_hint() {
    let f = Fixture::new();
    let id = failed_with_export(&f, "provider returned HTTP status 429");
    let dir = f.dir(&id);
    fs::write(dir.join("stderr.log"), format!("Limit resets at: {}\n", stamp(90))).unwrap();
    let observation = observe(&f, &id);
    assert_eq!(observation["state"], "failed", "{observation}");
    assert_eq!(observation["rate_limited"], json!(true), "{observation}");
    let hint = observation["retry_after_seconds"].as_u64().expect("bounded hint");
    assert!((60..=120).contains(&hint), "hint {hint} should track the 90s reset window");

    // The hint is clamped to the promised bounds, never zero and never open-ended.
    fs::write(dir.join("stderr.log"), format!("Limit resets at: {}\n", stamp(9_999))).unwrap();
    assert_eq!(observe(&f, &id)["retry_after_seconds"], json!(300));
    fs::write(dir.join("stderr.log"), format!("Limit resets at: {}\n", stamp(-600))).unwrap();
    assert_eq!(observe(&f, &id)["retry_after_seconds"], json!(1));
}

/// A punctuated stamp line still yields its hint, and the newest hint in the tail wins.
#[test]
fn rate_limit_hint_parses_punctuated_stamps_and_prefers_the_newest_line() {
    let f = Fixture::new();
    let id = failed_with_export(&f, "provider returned HTTP status 429");
    let dir = f.dir(&id);
    fs::write(dir.join("stderr.log"), format!("Limit resets at: {}. (in 90s)\n", stamp(90))).unwrap();
    let hint = observe(&f, &id)["retry_after_seconds"].as_u64().expect("punctuated stamp parses");
    assert!((60..=120).contains(&hint), "hint {hint} should track the 90s reset window");

    // An older stamp first and the newest last: the newest line is the one that counts.
    fs::write(dir.join("stderr.log"), format!("Limit resets at: {}\nLimit resets at: {}\n", stamp(600), stamp(45)))
        .unwrap();
    let hint = observe(&f, &id)["retry_after_seconds"].as_u64().expect("hint");
    assert!((30..=60).contains(&hint), "hint {hint} should track the newest 45s window");

    // Same for an explicit retry-after header.
    fs::write(dir.join("stderr.log"), "retry-after: 240\nretry-after: 20\n").unwrap();
    assert_eq!(observe(&f, &id)["retry_after_seconds"], json!(20));
}

#[test]
fn a_bare_429_in_ordinary_artifact_text_is_not_a_rate_limit() {
    let f = Fixture::new();
    let id = failed_with_export(&f, "worker exited with code 429 after 4290ms on pid 429");
    let dir = f.dir(&id);
    fs::write(dir.join("stderr.log"), "token 429 revoked; pid 1429; elapsed 429s\n").unwrap();
    let observation = observe(&f, &id);
    assert_eq!(observation["state"], "failed", "{observation}");
    assert!(observation.get("rate_limited").is_none(), "bare 429 must not classify: {observation}");
    assert!(observation.get("retry_after_seconds").is_none(), "{observation}");
    // The status output for every other run stays byte-compatible: no new keys at all.
    let text = f.cmd().args(["--json", "status", &id]).output().unwrap();
    assert!(!String::from_utf8_lossy(&text.stdout).contains("rate_limited"));
}

/// `HTTP 429` is explicit evidence; `HTTP status 4290` is a different number.
#[test]
fn http_429_matches_exactly_and_a_longer_status_number_does_not() {
    let f = Fixture::new();
    let matched = failed_with_export(&f, "provider returned HTTP 429");
    assert_eq!(observe(&f, &matched)["rate_limited"], json!(true));

    let longer = failed_with_export(&f, "upstream answered HTTP status 4290 and gave up");
    let observation = observe(&f, &longer);
    assert!(observation.get("rate_limited").is_none(), "4290 must not classify: {observation}");

    // The same boundary applies to the `status code` phrase.
    let code = failed_with_export(&f, "upstream answered status code 4291");
    assert!(observe(&f, &code).get("rate_limited").is_none(), "status code 4291 must not classify");
}

/// A launch that failed with a 429 message is rate-limited too, not only a launched worker.
#[test]
fn launch_failed_429_evidence_is_classified() {
    let f = Fixture::new();
    fs::write(f.skills.join("trust"), "").unwrap();
    let failed = f.dispatch("claude", &["--profile", "/tmp/profile"], 1);
    let id = failed["data"]["run_id"].as_str().unwrap().to_owned();
    let dir = f.dir(&id);
    assert_eq!(f.record(&id)["launch"]["state"], "failed");
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(
        dir.join("out/export.json"),
        json!({"outcome": "error", "error": {"message": "provider returned HTTP status 429"}}).to_string(),
    )
    .unwrap();
    fs::write(dir.join("stderr.log"), "retry-after: 30\n").unwrap();
    // Observation never queries a failed launch, so the evidence comes from its own artifacts.
    let observation = observe(&f, &id);
    assert_eq!(observation["state"], "failed", "{observation}");
    assert_eq!(observation["rate_limited"], json!(true), "{observation}");
    assert_eq!(observation["retry_after_seconds"], json!(30), "{observation}");
}

#[test]
fn rate_limit_evidence_is_read_from_the_current_attempt_artifacts() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(
        dir.join("out/export.json"),
        json!({"outcome": "error", "error": {"message": "Rate limit exceeded"}}).to_string(),
    )
    .unwrap();
    f.status("exited", "FAILED");
    // Attempt 1 is positively rate-limited, so a clean attempt 2 has evidence to lose.
    assert_eq!(observe(&f, &id)["rate_limited"], json!(true));

    // A resumed attempt reports its own suffixed artifacts, not attempt 1's.
    f.call(&["resume", &id, "--brief", f.root.join("brief.md").to_str().unwrap()], 0);
    fs::create_dir_all(dir.join("out2")).unwrap();
    fs::write(
        dir.join("out2/export.json"),
        json!({"outcome": "error", "error": {"message": "Rate limit exceeded for alpha-model"}}).to_string(),
    )
    .unwrap();
    fs::write(dir.join("stderr2.log"), "retry-after: 45\n").unwrap();
    // The resumed worker is pid 43211; the shared status helper reports attempt 1's pid.
    fs::write(f.skills.join("status"), "state=exited pid=43211\nverdict: FAILED\n").unwrap();
    let observation = observe(&f, &id);
    assert_eq!(observation["state"], "failed", "{observation}");
    assert_eq!(observation["rate_limited"], json!(true), "{observation}");
    assert_eq!(observation["retry_after_seconds"], json!(45), "{observation}");

    // Attempt 1's rate-limit evidence never leaks into a clean attempt 2 report.
    fs::write(dir.join("stderr2.log"), "no limit here\n").unwrap();
    fs::remove_file(dir.join("out2/export.json")).unwrap();
    let clean = observe(&f, &id);
    assert_eq!(clean["state"], "failed", "{clean}");
    assert!(clean.get("rate_limited").is_none(), "attempt 1 evidence must not carry: {clean}");
    assert!(clean.get("retry_after_seconds").is_none(), "{clean}");
}

#[test]
fn wait_entries_carry_the_same_additive_rate_limit_fields() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(
        dir.join("out/export.json"),
        json!({"outcome": "error", "error": {"message": "Too Many Requests from provider"}}).to_string(),
    )
    .unwrap();
    f.status("exited", "FAILED");
    let waited = f.call(&["wait", &id, "--timeout", "1"], 1);
    let entry = &waited["data"]["runs"][0];
    assert_eq!(entry["state"], "failed", "{waited}");
    assert_eq!(entry["rate_limited"], json!(true), "{entry}");
    assert!(entry.get("retry_after_seconds").is_none(), "no hint was present: {entry}");

    // A listed run carries the same observation shape as `status`.
    let listed = f.call(&["ls"], 0);
    assert_eq!(listed["data"]["runs"][0]["observation"]["rate_limited"], json!(true));
}

#[test]
fn rate_limit_evidence_is_read_from_the_tail_of_large_stderr() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    let mut log = "warning: noisy worker line\n".repeat(4_000);
    log.push_str("provider returned HTTP status 429\nretry-after: 30\n");
    fs::write(dir.join("stderr.log"), log).unwrap();
    f.status("exited", "FAILED");
    let observation = observe(&f, &id);
    assert_eq!(observation["rate_limited"], json!(true), "{observation}");
    assert_eq!(observation["retry_after_seconds"], json!(30), "{observation}");
}

/// Evidence outside the 64 KiB tail is not read; only what sits inside the window counts.
#[test]
fn rate_limit_evidence_outside_the_read_window_is_ignored() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::write(
        dir.join("stderr.log"),
        format!("provider returned HTTP status 429\n{}", "warning: noisy worker line\n".repeat(4_000)),
    )
    .unwrap();
    f.status("exited", "FAILED");
    let observation = observe(&f, &id);
    assert_eq!(observation["state"], "failed", "{observation}");
    assert!(observation.get("rate_limited").is_none(), "a marker outside the window is not read: {observation}");
}

#[test]
fn failure_detail_classifies_rate_limited_and_retryable_provider_errors() {
    let f = Fixture::new();
    // HTTP 429: rate_limited with a retryable detail and the matching http_status.
    let limited = failed_with_export(&f, "provider returned HTTP status 429");
    let observation = observe(&f, &limited);
    assert_eq!(observation["failure"]["class"], "rate_limited", "{observation}");
    assert_eq!(observation["failure"]["retryable"], json!(true), "{observation}");
    assert_eq!(observation["failure"]["http_status"], json!(429), "{observation}");
    assert_eq!(observation["failure"]["summary"], "provider returned HTTP status 429");
    assert_eq!(observation["rate_limited"], json!(true));

    // HTTP 500: a retryable provider_error, never rate_limited.
    let provider = failed_with_export(&f, "The model provider request failed with HTTP status 500: overloaded");
    let observation = observe(&f, &provider);
    assert_eq!(observation["failure"]["class"], "provider_error", "{observation}");
    assert_eq!(observation["failure"]["retryable"], json!(true), "{observation}");
    assert_eq!(observation["failure"]["http_status"], json!(500), "{observation}");
    assert!(observation.get("rate_limited").is_none(), "{observation}");

    // A retry_after hint is carried only for rate_limited failures.
    fs::write(f.dir(&limited).join("stderr.log"), "retry-after: 45\n").unwrap();
    let limited = observe(&f, &limited);
    assert_eq!(limited["failure"]["retry_after_seconds"], json!(45));
    assert_eq!(limited["retry_after_seconds"], json!(45));
}

#[test]
fn failure_detail_never_marks_terminated_usage_or_timeout_retryable() {
    let f = Fixture::new();
    for (outcome, expected) in [("terminated", "terminated"), ("usage_error", "usage_error"), ("deadline", "timeout")] {
        let id = f.launch("vibe");
        let dir = f.dir(&id);
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(
            dir.join("out/export.json"),
            json!({"outcome": outcome, "stop_reason": "finished", "usage": null, "error": {"message": "stopped"}})
                .to_string(),
        )
        .unwrap();
        f.status("exited", "FAILED");
        let observation = observe(&f, &id);
        assert_eq!(observation["failure"]["class"], expected, "{outcome}: {observation}");
        assert_eq!(observation["failure"]["retryable"], json!(false), "{outcome}: {observation}");
        assert!(observation.get("rate_limited").is_none(), "{outcome}: {observation}");
    }
}

/// A real `herder stop` classifies from the typed launch intent, never from stderr text.
#[test]
fn a_real_stop_classifies_terminated_from_the_typed_intent() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    // The status adapter's argv must name the active attempt's out dir for the stop to confirm it.
    f.write("skills/ps", &format!("vibe {}\n", dir.join("out").display()));
    let stopped = f.call(&["stop", &id], 0);
    let observation = &stopped["data"]["observation"];
    assert_eq!(observation["state"], "stopped", "{stopped}");
    // No artifact says "herder stop": the classification comes from Launch::Intent::Stopped.
    assert!(!dir.join("stderr.log").exists());
    assert_eq!(
        observation["failure"],
        json!({"class": "terminated", "retryable": false, "summary": "terminated"}),
        "{stopped}"
    );
    assert!(observation.get("rate_limited").is_none(), "{stopped}");
    // The same classification is served by every later observation of the stopped run.
    let status = observe(&f, &id);
    assert_eq!(status["failure"], observation["failure"], "{status}");
}

/// An earlier transient 429/500 in stderr never reclassifies a stopped run as retryable.
#[test]
fn a_stopped_run_with_earlier_rate_limit_or_http_error_evidence_stays_terminated() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    f.write("skills/ps", &format!("vibe {}\n", dir.join("out").display()));
    fs::write(
        dir.join("stderr.log"),
        "warning: provider returned HTTP status 429 (retrying)\nwarning: HTTP status 500 on attempt 2\nretry-after: 30\n",
    )
    .unwrap();
    let stopped = f.call(&["stop", &id], 0);
    let observation = &stopped["data"]["observation"];
    assert_eq!(observation["state"], "stopped", "{stopped}");
    assert_eq!(observation["failure"]["class"], "terminated", "{stopped}");
    assert_eq!(observation["failure"]["retryable"], json!(false), "{stopped}");
    // The newest matching line still names the HTTP status that was seen.
    assert_eq!(observation["failure"]["http_status"], json!(500), "{stopped}");
    assert!(observation.get("rate_limited").is_none(), "{stopped}");
    assert!(observation.get("retry_after_seconds").is_none(), "{stopped}");
}

/// Only HTTP error statuses count, and the newest matching line wins.
#[test]
fn http_status_ignores_success_codes_and_takes_the_newest_error_line() {
    let f = Fixture::new();
    // A 200 response never becomes an http_status at all.
    let ok = failed_with_export(&f, "upstream answered HTTP 200 with an empty body");
    let observation = observe(&f, &ok);
    assert_eq!(observation["failure"]["class"], "provider_error", "{observation}");
    assert_eq!(observation["failure"]["retryable"], json!(false), "{observation}");
    assert!(observation["failure"].get("http_status").is_none(), "{observation}");

    // An earlier 200 followed by a terminal 500 is a retryable provider error.
    let later = failed_with_export(&f, "GET /health HTTP 200 OK\nprovider returned HTTP status 500");
    let observation = observe(&f, &later);
    assert_eq!(observation["failure"]["class"], "provider_error", "{observation}");
    assert_eq!(observation["failure"]["http_status"], json!(500), "{observation}");
    assert_eq!(observation["failure"]["retryable"], json!(true), "{observation}");

    // An earlier 404 followed by a terminal 429 on the same line is a rate limit.
    let limited = failed_with_export(&f, "cache lookup status code 404; provider returned HTTP 429");
    let observation = observe(&f, &limited);
    assert_eq!(observation["failure"]["class"], "rate_limited", "{observation}");
    assert_eq!(observation["failure"]["http_status"], json!(429), "{observation}");
    assert_eq!(observation["failure"]["retryable"], json!(true), "{observation}");
}

#[test]
fn launch_failed_classifies_five_hundred_as_provider_error_and_429_as_rate_limited() {
    let f = Fixture::new();
    fs::write(f.skills.join("trust"), "").unwrap();
    for (message, class, retryable, http) in [
        ("provider returned HTTP status 500", "provider_error", true, 500),
        ("provider returned HTTP status 429", "rate_limited", true, 429),
        ("provider returned HTTP status 400", "provider_error", false, 400),
    ] {
        let failed = f.dispatch("claude", &["--profile", "/tmp/profile"], 1);
        let id = failed["data"]["run_id"].as_str().unwrap().to_owned();
        let dir = f.dir(&id);
        assert_eq!(f.record(&id)["launch"]["state"], "failed");
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("out/export.json"), json!({"outcome": "error", "error": {"message": message}}).to_string())
            .unwrap();
        let observation = observe(&f, &id);
        assert_eq!(observation["failure"]["class"], class, "{message}: {observation}");
        assert_eq!(observation["failure"]["retryable"], json!(retryable), "{message}: {observation}");
        assert_eq!(observation["failure"]["http_status"], json!(http), "{message}: {observation}");
    }
}

#[test]
fn failed_stderr_summary_skips_keychain_boilerplate_and_caps_length() {
    let f = Fixture::new();
    let id = failed_with_export(&f, "");
    let dir = f.dir(&id);
    fs::write(
        dir.join("stderr.log"),
        "noise\nReading API keys from the macOS Keychain (set them as environment variables to skip this)\nfatal: connection reset by peer\n",
    )
    .unwrap();
    let observation = observe(&f, &id);
    assert_eq!(observation["failure"]["summary"], "fatal: connection reset by peer", "{observation}");

    // A single noisy line is collapsed to one line and capped at 200 characters.
    let long = format!("{}end", "BeeF ".repeat(80));
    fs::write(dir.join("stderr.log"), format!("{long}\n")).unwrap();
    let summary = observe(&f, &id)["failure"]["summary"].as_str().unwrap().to_owned();
    assert_eq!(summary.chars().count(), 200, "{summary}");
    assert!(!summary.contains('\n'));
}

#[test]
fn finished_runs_stay_byte_identical_with_no_failure_field() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(
        dir.join("out/export.json"),
        json!({
            "outcome": "finished",
            "usage": {"input_tokens": 10, "output_tokens": 5, "cached_input_tokens": 3},
            "cost_usd": 0.0,
            "config": {"active_model": "alias-1", "models": {}},
        })
        .to_string(),
    )
    .unwrap();
    f.status("exited", "COMPLETED");
    let status = f.call(&["status", &id], 0);
    let observation = &status["data"]["observation"];
    // The finished observation is pinned: no failure, rate_limited or retry_after_seconds key.
    assert_eq!(observation, &json!({"state":"finished","evidence":"state=exited pid=43210\nverdict: COMPLETED\n"}));
    let text = f.cmd().args(["--json", "status", &id]).output().unwrap();
    assert!(!String::from_utf8_lossy(&text.stdout).contains("failure"));
}

#[test]
fn wait_entries_carry_the_same_structured_failure_detail() {
    let f = Fixture::new();
    let id = failed_with_export(&f, "provider returned HTTP status 500");
    let waited = f.call(&["wait", &id, "--timeout", "1"], 1);
    let entry = &waited["data"]["runs"][0];
    assert_eq!(entry["failure"]["class"], "provider_error", "{entry}");
    assert_eq!(entry["failure"]["http_status"], json!(500), "{entry}");
    assert_eq!(entry["failure"]["retryable"], json!(true), "{entry}");
    // ls carries the same failure detail on the observation.
    let listed = f.call(&["ls"], 0);
    assert_eq!(listed["data"]["runs"][0]["observation"]["failure"], entry["failure"]);
}

#[test]
fn vibe_limit_stop_outcomes_are_never_reclassified_retryable_by_stderr_429_or_500() {
    let f = Fixture::new();
    for outcome in ["turn_limit", "token_limit", "price_limit", "length"] {
        let id = f.launch("vibe");
        let dir = f.dir(&id);
        fs::create_dir_all(dir.join("out")).unwrap();
        fs::write(dir.join("out/export.json"), json!({"outcome": outcome}).to_string()).unwrap();
        fs::write(dir.join("stderr.log"), "transient HTTP status 429\nretry-after: 30\nHTTP status 503\n").unwrap();
        f.status("exited", "STOPPED");
        let observation = observe(&f, &id);
        assert_eq!(observation["state"], "stopped", "{outcome}: {observation}");
        assert_eq!(observation["failure"]["class"], "terminated", "{outcome}: {observation}");
        assert_eq!(observation["failure"]["retryable"], json!(false), "{outcome}: {observation}");
        assert!(observation.get("rate_limited").is_none(), "{outcome}: {observation}");
    }
}

#[test]
fn busy_lock_observation_of_recorded_terminal_runs_still_emits_failure_detail() {
    let f = Fixture::new();
    // Stopped via herder stop (typed Intent::Stopped).
    let stopped_id = f.launch("vibe");
    let stopped_dir = f.dir(&stopped_id);
    f.write("skills/ps", &format!("vibe {}\n", stopped_dir.join("out").display()));
    f.call(&["stop", &stopped_id], 0);
    // Hold run.lock exclusively so status takes the busy-lock read snapshot path.
    let stop_lock = fs::OpenOptions::new().read(true).write(true).open(stopped_dir.join("run.lock")).unwrap();
    stop_lock.try_lock().unwrap();
    let stopped_obs = observe(&f, &stopped_id);
    assert_eq!(stopped_obs["state"], "stopped", "{stopped_obs}");
    assert_eq!(stopped_obs["failure"]["class"], "terminated", "{stopped_obs}");
    assert_eq!(stopped_obs["failure"]["retryable"], json!(false), "{stopped_obs}");
    drop(stop_lock);

    // Launch::Failed run observed while run.lock is held.
    fs::write(f.skills.join("trust"), "").unwrap();
    let failed = f.dispatch("claude", &["--profile", "/tmp/profile"], 1);
    let failed_id = failed["data"]["run_id"].as_str().unwrap().to_owned();
    let failed_dir = f.dir(&failed_id);
    assert_eq!(f.record(&failed_id)["launch"]["state"], "failed");
    let fail_lock = fs::OpenOptions::new().read(true).write(true).open(failed_dir.join("run.lock")).unwrap();
    fail_lock.try_lock().unwrap();
    let failed_obs = observe(&f, &failed_id);
    assert_eq!(failed_obs["state"], "failed", "{failed_obs}");
    assert_eq!(failed_obs["failure"]["class"], "launch_failed", "{failed_obs}");
    assert_eq!(failed_obs["failure"]["retryable"], json!(false), "{failed_obs}");
    drop(fail_lock);
}

#[test]
fn executor_reported_stop_classifies_terminated_even_without_herder_stop_or_export() {
    let f = Fixture::new();
    // Executor reports STOPPED with empty stderr and no export (never process_died).
    let bare = f.launch("vibe");
    f.status("exited", "STOPPED");
    let bare_obs = observe(&f, &bare);
    assert_eq!(bare_obs["state"], "stopped", "{bare_obs}");
    assert_eq!(bare_obs["failure"]["class"], "terminated", "{bare_obs}");
    assert_eq!(bare_obs["failure"]["retryable"], json!(false), "{bare_obs}");

    // Executor reports STOPPED with an earlier 429 in stderr (never retryable rate_limited).
    let prior_429 = f.launch("vibe");
    fs::write(f.dir(&prior_429).join("stderr.log"), "HTTP status 429 Too Many Requests\nretry-after: 30\n").unwrap();
    f.status("exited", "STOPPED");
    let obs = observe(&f, &prior_429);
    assert_eq!(obs["state"], "stopped", "{obs}");
    assert_eq!(obs["failure"]["class"], "terminated", "{obs}");
    assert_eq!(obs["failure"]["retryable"], json!(false), "{obs}");
    assert!(obs.get("rate_limited").is_none(), "{obs}");
}

#[test]
fn adapter_reported_failed_verdict_is_not_misclassified_as_process_died() {
    let f = Fixture::new();
    // Missing executor result (verdict: DIED) with empty stderr classifies as process_died.
    let died = f.launch("codex");
    f.status("exited", "DIED");
    let died_obs = observe(&f, &died);
    assert_eq!(died_obs["state"], "failed", "{died_obs}");
    assert_eq!(died_obs["failure"]["class"], "process_died", "{died_obs}");
    assert_eq!(died_obs["failure"]["retryable"], json!(false), "{died_obs}");

    // Explicitly reported failure (verdict: FAILED, e.g. Codex turn.failed) with empty stderr
    // and no Vibe export classifies as unknown rather than process_died.
    let failed = f.launch("codex");
    f.status("exited", "FAILED");
    let failed_obs = observe(&f, &failed);
    assert_eq!(failed_obs["state"], "failed", "{failed_obs}");
    assert_eq!(failed_obs["failure"]["class"], "unknown", "{failed_obs}");
    assert_eq!(failed_obs["failure"]["retryable"], json!(false), "{failed_obs}");

    // Claude `state=failed` (no script verdict, no export/stderr) also stays unknown, never process_died.
    let claude = f.launch("claude");
    f.agents("idle", "failed", "native-session");
    let claude_obs = observe(&f, &claude);
    assert_eq!(claude_obs["state"], "failed", "{claude_obs}");
    assert_eq!(claude_obs["failure"]["class"], "unknown", "{claude_obs}");
    assert_eq!(claude_obs["failure"]["retryable"], json!(false), "{claude_obs}");
}
