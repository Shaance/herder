use super::*;

fn write_jsonl(path: &Path, lines: &[Value]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let text = lines.iter().map(|line| line.to_string()).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(path, text).unwrap();
}

fn vibe_export() -> Value {
    json!({
        "outcome": "finished",
        "usage": {"input_tokens": 692309, "output_tokens": 10922, "cached_input_tokens": 584647, "total_tokens": 703231},
        "cost_usd": 2.987676,
        "config": {"active_model": "claude-opus-5-5-custom", "models": {"claude-opus-5-5-custom": {"name": "azure_ai/claude-opus-5-5"}}},
    })
}

#[test]
fn vibe_settlement_records_attempt_usage_in_record_and_status() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(dir.join("out/export.json"), vibe_export().to_string()).unwrap();
    f.status("exited", "COMPLETED");
    let status = f.call(&["status", &id], 0);
    assert_eq!(status["data"]["observation"]["state"], "finished");
    let usage = &status["data"]["run"]["attempt_usage"][0];
    assert_eq!(usage["attempt"], 1);
    assert_eq!(usage["source"], "vibe_export");
    assert_eq!(usage["effective_model"], "azure_ai/claude-opus-5-5");
    assert_eq!(usage["input_tokens"], 692309);
    assert_eq!(usage["output_tokens"], 10922);
    assert_eq!(usage["cache_read_tokens"], 584647);
    assert_eq!(usage["cost_usd"], 2.987676);
    assert!(usage.get("cache_write_tokens").is_none());
    assert!(usage.get("unknown_reason").is_none());
    // Persisted in run.json, and the human status prints a compact usage line.
    let record = f.record(&id);
    assert_eq!(record["attempt_usage"][0]["source"], "vibe_export");
    let human = f.cmd().args(["status", &id]).output().unwrap();
    let text = String::from_utf8(human.stdout).unwrap();
    assert!(text.contains("usage: attempt 1 via vibe_export model=azure_ai/claude-opus-5-5"), "{text}");
    assert!(text.contains("tokens=692309in/10922out cache_read=584647 cost_usd=2.987676"), "{text}");
}

#[test]
fn codex_settlement_sums_turns_and_enriches_model_from_rollout() {
    let f = Fixture::new();
    let id = f.launch("codex");
    let dir = f.dir(&id);
    write_jsonl(
        &dir.join("events.jsonl"),
        &[
            json!({"type": "turn.completed", "usage": {"input_tokens": 96886, "cached_input_tokens": 69678, "cache_write_input_tokens": 27193, "output_tokens": 1059}}),
            json!({"type": "turn.completed", "usage": {"input_tokens": 100, "cached_input_tokens": 60, "cache_write_input_tokens": 30, "output_tokens": 10}}),
        ],
    );
    // The rollout lives outside the run dir; an old date exercises the bounded fallback walk.
    let codex_home = f.root.join("codex-home");
    write_jsonl(
        &codex_home.join("sessions/2000/01/01/rollout-2000-01-01T00-00-00-native-1.jsonl"),
        &[json!({"type": "turn_context", "payload": {"model": "azure_ai/gpt-6.3-astra"}})],
    );
    f.status("exited", "COMPLETED");
    let mut cmd = f.cmd();
    cmd.env("CODEX_HOME", &codex_home);
    let status = Fixture::call_with(&mut cmd, &["status", &id], 0);
    let usage = &status["data"]["run"]["attempt_usage"][0];
    assert_eq!(usage["source"], "codex_events");
    assert_eq!(usage["input_tokens"], 96986);
    assert_eq!(usage["output_tokens"], 1069);
    assert_eq!(usage["cache_read_tokens"], 69738);
    assert_eq!(usage["cache_write_tokens"], 27223);
    assert_eq!(usage["effective_model"], "azure_ai/gpt-6.3-astra");
    assert!(usage.get("cost_usd").is_none());
    assert_eq!(f.record(&id)["attempt_usage"][0]["source"], "codex_events");
}

#[test]
fn claude_settlement_reads_cost_state_and_gateway_rewritten_model() {
    let f = Fixture::new();
    let id = f.launch("claude");
    // profile is None, so the transcript lives under $HOME/.claude (the fixture home).
    let home = f.root.join("fixture-home");
    write_jsonl(
        &home.join(".claude/projects/-repo/native-session.jsonl"),
        &[
            json!({
                "type": "assistant", "isSidechain": false,
                "message": {"id": "m1", "model": "vertex_ai/gemini-4-neon", "usage": {
                    "input_tokens": 18, "output_tokens": 10011, "cache_read_input_tokens": 609028, "cache_creation_input_tokens": 87180,
                }},
            }),
            json!({
                "type": "cost-state", "totalCostUSD": 1.7931436, "hasUnknownModelCost": false,
                "modelUsage": {
                    "azure_ai/claude-opus-5-5": {"inputTokens": 202523, "outputTokens": 30708, "cacheReadInputTokens": 1439615, "cacheCreationInputTokens": 0},
                },
            }),
        ],
    );
    f.agents("idle", "done", "native-session");
    let status = f.call(&["status", &id], 0);
    assert_eq!(status["data"]["observation"]["state"], "finished");
    let usage = &status["data"]["run"]["attempt_usage"][0];
    assert_eq!(usage["source"], "claude_cost_state");
    assert_eq!(usage["input_tokens"], 202523 + 1439615);
    assert_eq!(usage["output_tokens"], 30708);
    assert_eq!(usage["cache_read_tokens"], 1439615);
    assert_eq!(usage["cache_write_tokens"], 0);
    assert_eq!(usage["cost_usd"], 1.7931436);
    assert_eq!(usage["effective_model"], "vertex_ai/gemini-4-neon");
    assert_eq!(f.record(&id)["attempt_usage"][0]["source"], "claude_cost_state");
}

#[test]
fn agy_settlement_records_unknown_usage_without_guessing() {
    let f = Fixture::new();
    let id = f.dispatch("agy", &["--model", "gemini-4-neon-high"], 0)["data"]["run_id"].as_str().unwrap().to_owned();
    f.status("exited", "COMPLETED");
    let status = f.call(&["status", &id], 0);
    assert_eq!(status["data"]["observation"]["state"], "finished");
    let usage = &status["data"]["run"]["attempt_usage"][0];
    assert_eq!(usage["source"], "agy_events");
    assert_eq!(usage["unknown_reason"], "executor_does_not_report_usage");
    assert!(usage.get("input_tokens").is_none());
    assert!(usage.get("effective_model").is_none());
}

#[test]
fn read_only_work_show_never_records_usage() {
    let f = Fixture::new();
    fs::write(f.skills.join(".herder-passive-status-v1"), "").unwrap();
    let goal = "usage-goal";
    let id = f.dispatch("vibe", &["--goal", goal], 0)["data"]["run_id"].as_str().unwrap().to_owned();
    let dir = f.dir(&id);
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(dir.join("out/export.json"), vibe_export().to_string()).unwrap();
    f.status("exited", "COMPLETED");
    let before = fs::read(dir.join("run.json")).unwrap();
    // The passive snapshot observes the terminal state but must not persist anything.
    let show = f.call(&["work", "show", goal, "--repo", "."], 0);
    assert_eq!(show["data"]["runs"][0]["observation"]["state"], "finished");
    assert_eq!(before, fs::read(dir.join("run.json")).unwrap());
    assert!(f.record(&id).get("attempt_usage").is_none());
    // A writable observation afterwards records the usage normally.
    let status = f.call(&["status", &id], 0);
    assert_eq!(status["data"]["run"]["attempt_usage"][0]["source"], "vibe_export");
}

#[test]
fn vibe_resume_omits_model_while_codex_resume_keeps_it() {
    let f = Fixture::new();
    let brief = f.root.join("brief.md");
    let brief = brief.to_str().unwrap();
    let vibe = f.dispatch("vibe", &["--model", "model-x"], 0)["data"]["run_id"].as_str().unwrap().to_owned();
    let launch_args = fs::read_to_string(f.state.join("launch-args")).unwrap();
    assert!(launch_args.contains("--model\nmodel-x"), "{launch_args}");
    f.status("exited", "COMPLETED");
    f.call(&["resume", &vibe, "--brief", brief], 0);
    let resume_args = fs::read_to_string(f.state.join("resume-args")).unwrap();
    assert!(!resume_args.contains("--model"), "vibe resume must not pass --model: {resume_args}");

    let codex = f.dispatch("codex", &["--model", "model-y"], 0)["data"]["run_id"].as_str().unwrap().to_owned();
    f.status("exited", "COMPLETED");
    f.call(&["resume", &codex, "--brief", brief], 0);
    let resume_args = fs::read_to_string(f.state.join("resume-args")).unwrap();
    assert!(resume_args.contains("--model\nmodel-y"), "codex resume keeps --model: {resume_args}");
}

#[test]
fn status_vibe_sh_handles_null_config_exports() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(dir.join("run.pid"), "99999999").unwrap();
    write_jsonl(
        &dir.join("events.jsonl"),
        &[json!({"type": "message", "role": "assistant", "content": [{"type": "text", "text": "hi"}]})],
    );
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(
        dir.join("out/export.json"),
        json!({
            "outcome": "usage_error", "usage": null, "cost_usd": null, "config": null, "steps": null,
            "error": {"message": "price limit reached"},
        })
        .to_string(),
    )
    .unwrap();
    let script = concat!(env!("CARGO_MANIFEST_DIR"), "/vendor/ai-skills/vibe-implementer/scripts/status_vibe.sh");
    let out = Command::new("bash").arg(script).arg(dir).env("HERDER_STATUS_READ_ONLY", "1").output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "status_vibe.sh crashed on a null-config export: {stdout}{stderr}");
    assert!(stdout.contains("route=unknown"), "{stdout}");
    assert!(stdout.contains("verdict: FAILED (usage_error)"), "{stdout}");
}
