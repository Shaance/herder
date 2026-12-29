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

#[test]
fn rate_limited_is_set_from_a_429_export_with_a_bounded_retry_hint() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(
        dir.join("out/export.json"),
        json!({"outcome": "error", "error": {"message": "provider returned HTTP status 429"}}).to_string(),
    )
    .unwrap();
    fs::write(dir.join("stderr.log"), format!("Limit resets at: {}\n", stamp(90))).unwrap();
    f.status("exited", "FAILED");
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

#[test]
fn a_bare_429_in_ordinary_artifact_text_is_not_a_rate_limit() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(
        dir.join("out/export.json"),
        json!({"outcome": "error", "error": {"message": "worker exited with code 429 after 4290ms on pid 429"}})
            .to_string(),
    )
    .unwrap();
    fs::write(dir.join("stderr.log"), "token 429 revoked; pid 1429; elapsed 429s\n").unwrap();
    f.status("exited", "FAILED");
    let observation = observe(&f, &id);
    assert_eq!(observation["state"], "failed", "{observation}");
    assert!(observation.get("rate_limited").is_none(), "bare 429 must not classify: {observation}");
    assert!(observation.get("retry_after_seconds").is_none(), "{observation}");
    // The status output for every other run stays byte-compatible: no new keys at all.
    let text = f.cmd().args(["--json", "status", &id]).output().unwrap();
    assert!(!String::from_utf8_lossy(&text.stdout).contains("rate_limited"));
}

#[test]
fn rate_limit_evidence_is_read_from_the_current_attempt_artifacts() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(dir.join("out/export.json"), json!({"outcome": "finished"}).to_string()).unwrap();
    f.status("exited", "COMPLETED");
    assert_eq!(observe(&f, &id)["state"], "finished");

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

    // Attempt 1's clean artifacts never leak into a rate-limited attempt 2 report.
    fs::write(dir.join("stderr2.log"), "no limit here\n").unwrap();
    fs::remove_file(dir.join("out2/export.json")).unwrap();
    assert!(observe(&f, &id).get("rate_limited").is_none(), "evidence must come from this attempt");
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
