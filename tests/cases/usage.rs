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

/// The Vibe unified session store layout: `<save_dir>/unified/<session-id>/{meta.json,target/session.events.N.jsonl}`.
fn write_unified(save_dir: &Path, session_id: &str, meta: Option<Value>, event_files: &[Vec<Value>]) {
    let dir = save_dir.join("unified").join(session_id);
    fs::create_dir_all(dir.join("target")).unwrap();
    if let Some(meta) = meta {
        fs::write(dir.join("meta.json"), meta.to_string()).unwrap();
    }
    for (index, lines) in event_files.iter().enumerate() {
        write_jsonl(&dir.join(format!("target/session.events.{index}.jsonl")), lines);
    }
}

fn usage_session_updated(turn_id: &str, input: u64, output: u64, cached: u64) -> Value {
    json!({
        "eventId": "local:events:1", "emittedAt": 1798564122524_i64, "sessionId": "s-1",
        "payload": {
            "type": "session_usage_updated",
            "usage": {"inputTokens": input, "outputTokens": output, "cachedInputTokens": cached},
            "turn": {"id": turn_id, "usage": {"inputTokens": input, "outputTokens": output, "cachedInputTokens": cached}},
        },
    })
}

fn terminated_export(has_config: bool) -> Value {
    json!({
        "outcome": "terminated",
        "stop_reason": "interrupted",
        "error": null,
        "usage": null,
        "cost_usd": null,
        "config": if has_config {
            json!({"active_model": "vibe-model-alias", "models": {"vibe-model-alias": {"name": "provider/vibe-model"}}})
        } else {
            Value::Null
        },
    })
}

#[test]
fn stopped_vibe_usage_matches_the_attempts_turn_event_in_the_unified_store() {
    let f = Fixture::new();
    let save_dir = f.root.join("vibe-sessions");
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::write(dir.join("vibe-session-save-dir"), format!("{}\n", save_dir.display())).unwrap();
    write_jsonl(&dir.join("events.jsonl"), &[json!({"type": "message", "turnId": "turn-two"})]);
    // Two turns of session events: only the matching turn's usage counts for this attempt.
    write_unified(
        &save_dir,
        "native-1",
        Some(json!({"session_id": "native-1", "child_sessions": [], "token_usage": {
            "input_tokens": 999, "output_tokens": 999, "cached_input_tokens": 0,
        }})),
        &[vec![usage_session_updated("turn-one", 100, 10, 60), usage_session_updated("turn-two", 250, 25, 200)]],
    );
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(dir.join("out/export.json"), terminated_export(false).to_string()).unwrap();
    f.status("exited", "STOPPED");
    let status = f.call(&["status", &id], 0);
    let usage = &status["data"]["run"]["attempt_usage"][0];
    assert_eq!(usage["source"], "vibe_session_events", "{usage}");
    assert_eq!(usage["input_tokens"], 250, "{usage}");
    assert_eq!(usage["output_tokens"], 25, "{usage}");
    assert_eq!(usage["cache_read_tokens"], 200, "{usage}");
    // A clean terminated stop leaves the token totals complete and USD unestimated.
    assert!(usage.get("cost_usd").is_none(), "{usage}");
    assert!(usage.get("unknown_reason").is_none(), "{usage}");
}

#[test]
fn stopped_vibe_usage_falls_back_to_cumulative_meta_delta_and_fails_closed_without_baseline() {
    let f = Fixture::new();
    let save_dir = f.root.join("vibe-sessions");
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::write(dir.join("vibe-session-save-dir"), format!("{}\n", save_dir.display())).unwrap();
    write_unified(
        &save_dir,
        "native-1",
        Some(json!({"session_id": "native-1", "child_sessions": [], "token_usage": {
            "input_tokens": 250, "output_tokens": 25, "cached_input_tokens": 200,
        }})),
        &[],
    );
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(dir.join("out/export.json"), terminated_export(false).to_string()).unwrap();
    f.status("exited", "STOPPED");
    let status = f.call(&["status", &id], 0);
    let usage = &status["data"]["run"]["attempt_usage"][0];
    assert_eq!(usage["source"], "vibe_session_meta", "{usage}");
    assert_eq!(usage["input_tokens"], 250, "{usage}");
    assert_eq!(usage["output_tokens"], 25, "{usage}");
    assert_eq!(usage["cache_read_tokens"], 200, "{usage}");

    // Attempt 2: the cumulative meta includes attempt 1, so it must be subtracted through ctx.delta.
    f.call(&["resume", &id, "--brief", f.root.join("brief.md").to_str().unwrap()], 0);
    fs::write(
        save_dir.join("unified/native-1/meta.json"),
        json!({"session_id": "native-1", "child_sessions": [], "token_usage": {
            "input_tokens": 400, "output_tokens": 45, "cached_input_tokens": 300,
        }})
        .to_string(),
    )
    .unwrap();
    fs::create_dir_all(dir.join("out2")).unwrap();
    fs::write(dir.join("out2/export.json"), terminated_export(false).to_string()).unwrap();
    fs::write(f.skills.join("status"), "state=exited pid=43211\nverdict: STOPPED (terminated)\n").unwrap();
    let second = f.call(&["status", &id], 0);
    let usage = &second["data"]["run"]["attempt_usage"][1];
    assert_eq!(usage["attempt"], 2, "{usage}");
    assert_eq!(usage["source"], "vibe_session_meta", "{usage}");
    assert_eq!(usage["input_tokens"], 150, "{usage}");
    assert_eq!(usage["output_tokens"], 20, "{usage}");
    assert_eq!(usage["cache_read_tokens"], 100, "{usage}");
    assert!(usage.get("unknown_reason").is_none(), "{usage}");
}

/// A normal finished attempt 1 (no cache-write counter in the export) is still an exact
/// baseline for attempt 2's cumulative `meta.json` delta.
#[test]
fn finished_vibe_export_attempt_is_a_clean_baseline_for_a_stopped_second_attempt() {
    let f = Fixture::new();
    let save_dir = f.root.join("vibe-sessions");
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::write(dir.join("vibe-session-save-dir"), format!("{}\n", save_dir.display())).unwrap();
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(dir.join("out/export.json"), vibe_export().to_string()).unwrap();
    f.status("exited", "COMPLETED");
    let first = f.call(&["status", &id], 0);
    let usage = &first["data"]["run"]["attempt_usage"][0];
    assert_eq!(usage["source"], "vibe_export", "{usage}");
    assert!(usage.get("cache_write_tokens").is_none(), "{usage}");
    assert!(usage.get("unknown_reason").is_none(), "{usage}");

    // Attempt 2 is stopped after the session store's cumulative total grew.
    f.call(&["resume", &id, "--brief", f.root.join("brief.md").to_str().unwrap()], 0);
    write_unified(
        &save_dir,
        "native-1",
        Some(json!({"session_id": "native-1", "child_sessions": [], "token_usage": {
            "input_tokens": 800000, "output_tokens": 20000, "cached_input_tokens": 600000,
        }})),
        &[],
    );
    fs::create_dir_all(dir.join("out2")).unwrap();
    fs::write(dir.join("out2/export.json"), terminated_export(false).to_string()).unwrap();
    fs::write(f.skills.join("status"), "state=exited pid=43211\nverdict: STOPPED (terminated)\n").unwrap();
    let second = f.call(&["status", &id], 0);
    let usage = &second["data"]["run"]["attempt_usage"][1];
    assert_eq!(usage["attempt"], 2, "{usage}");
    assert_eq!(usage["source"], "vibe_session_meta", "{usage}");
    assert_eq!(usage["input_tokens"], 800000 - 692309, "{usage}");
    assert_eq!(usage["output_tokens"], 20000 - 10922, "{usage}");
    assert_eq!(usage["cache_read_tokens"], 600000 - 584647, "{usage}");
    assert!(usage.get("unknown_reason").is_none(), "{usage}");
}

/// A pre-turn `usage_error` export never pulls the session's earlier tokens.
#[test]
fn usage_error_export_records_no_tokens_from_the_session_store() {
    let f = Fixture::new();
    let save_dir = f.root.join("vibe-sessions");
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::write(dir.join("vibe-session-save-dir"), format!("{}\n", save_dir.display())).unwrap();
    write_jsonl(&dir.join("events.jsonl"), &[json!({"type": "message", "turnId": "turn-one"})]);
    write_unified(
        &save_dir,
        "native-1",
        Some(json!({"session_id": "native-1", "child_sessions": [], "token_usage": {
            "input_tokens": 999, "output_tokens": 99, "cached_input_tokens": 0,
        }})),
        &[vec![usage_session_updated("turn-one", 999, 99, 0)]],
    );
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(
        dir.join("out/export.json"),
        json!({"outcome": "usage_error", "usage": null, "cost_usd": null, "config": null,
            "error": {"message": "price limit reached"}})
        .to_string(),
    )
    .unwrap();
    f.status("exited", "FAILED");
    let status = f.call(&["status", &id], 0);
    let usage = &status["data"]["run"]["attempt_usage"][0];
    assert_eq!(usage["source"], "vibe_export", "{usage}");
    assert!(usage.get("input_tokens").is_none(), "{usage}");
    assert_eq!(usage["unknown_reason"], "export_usage_null", "{usage}");
}

/// A corrupt trailing event in the attempt's own stream fails the recovery closed.
#[test]
fn corrupt_event_stream_fails_vibe_usage_recovery_closed() {
    let f = Fixture::new();
    let save_dir = f.root.join("vibe-sessions");
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::write(dir.join("vibe-session-save-dir"), format!("{}\n", save_dir.display())).unwrap();
    fs::write(dir.join("events.jsonl"), "{\"type\":\"message\",\"turnId\":\"turn-one\"}\n{broken\n").unwrap();
    write_unified(
        &save_dir,
        "native-1",
        Some(json!({"session_id": "native-1", "child_sessions": [], "token_usage": {
            "input_tokens": 250, "output_tokens": 25, "cached_input_tokens": 200,
        }})),
        &[vec![usage_session_updated("turn-one", 250, 25, 200)]],
    );
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(dir.join("out/export.json"), terminated_export(false).to_string()).unwrap();
    f.status("exited", "STOPPED");
    let status = f.call(&["status", &id], 0);
    let usage = &status["data"]["run"]["attempt_usage"][0];
    assert_eq!(usage["source"], "vibe_session_events", "{usage}");
    assert!(usage.get("input_tokens").is_none(), "{usage}");
    assert_eq!(usage["unknown_reason"], "malformed_usage_stream", "{usage}");
}

#[test]
fn stopped_vibe_usage_meta_fallback_fails_closed_without_a_clean_attempt_two_baseline() {
    let f = Fixture::new();
    let save_dir = f.root.join("vibe-sessions");
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::write(dir.join("vibe-session-save-dir"), format!("{}\n", save_dir.display())).unwrap();
    write_unified(
        &save_dir,
        "native-1",
        Some(json!({"session_id": "native-1", "child_sessions": [], "token_usage": {
            "input_tokens": 400, "output_tokens": 45, "cached_input_tokens": 300,
        }})),
        &[],
    );
    // Attempt 1 settles without export (hard kill), so its meta entry is partial and is never a
    // clean baseline for attempt 2's cumulative delta.
    f.status("exited", "DIED");
    let first = f.call(&["status", &id], 0);
    assert_eq!(first["data"]["run"]["attempt_usage"][0]["unknown_reason"], "partial_session_meta");
    f.call(&["resume", &id, "--brief", f.root.join("brief.md").to_str().unwrap()], 0);
    fs::create_dir_all(dir.join("out2")).unwrap();
    fs::write(dir.join("out2/export.json"), terminated_export(false).to_string()).unwrap();
    fs::write(f.skills.join("status"), "state=exited pid=43211\nverdict: STOPPED (terminated)\n").unwrap();
    let second = f.call(&["status", &id], 0);
    let usage = &second["data"]["run"]["attempt_usage"][1];
    assert_eq!(usage["attempt"], 2, "{usage}");
    assert!(usage.get("input_tokens").is_none(), "{usage}");
    assert_eq!(usage["unknown_reason"], "missing_prior_attempt_baseline", "{usage}");
}

#[test]
fn stopped_vibe_usage_marks_child_sessions_and_missing_export_partial() {
    let f = Fixture::new();
    let save_dir = f.root.join("vibe-sessions");
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::write(dir.join("vibe-session-save-dir"), format!("{}\n", save_dir.display())).unwrap();
    write_unified(
        &save_dir,
        "native-1",
        Some(json!({"session_id": "native-1", "child_sessions": ["sub-1"], "token_usage": {
            "input_tokens": 250, "output_tokens": 25, "cached_input_tokens": 200,
        }})),
        &[],
    );
    // No export.json at all (hard SIGKILL): the recovered meta is partial.
    f.status("exited", "DIED");
    let status = f.call(&["status", &id], 0);
    let usage = &status["data"]["run"]["attempt_usage"][0];
    assert_eq!(usage["source"], "vibe_session_meta", "{usage}");
    assert_eq!(usage["input_tokens"], 250, "{usage}");
    assert!(usage.get("cost_usd").is_none(), "{usage}");
    assert_eq!(usage["unknown_reason"], "excludes_subagent_usage", "{usage}");

    // A child session with a clean terminated export still marks excludes_subagent_usage.
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(dir.join("out/export.json"), terminated_export(false).to_string()).unwrap();
    f.status("exited", "STOPPED");
    let listed = f.call(&["ls"], 0);
    let usage = &listed["data"]["runs"][0]["observation"];
    assert_eq!(usage["state"], "stopped");
    assert_eq!(listed["data"]["runs"][0]["run"]["attempt_usage"][0]["unknown_reason"], "excludes_subagent_usage");
}

#[test]
fn stopped_vibe_usage_without_export_and_without_children_stays_partial_session_meta() {
    let f = Fixture::new();
    let save_dir = f.root.join("vibe-sessions");
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::write(dir.join("vibe-session-save-dir"), format!("{}\n", save_dir.display())).unwrap();
    write_unified(
        &save_dir,
        "native-1",
        Some(json!({"session_id": "native-1", "child_sessions": [], "token_usage": {
            "input_tokens": 250, "output_tokens": 25, "cached_input_tokens": 200,
        },
        "config": {"active_model": "alias", "model_name": "provider/observed-model"}})),
        &[],
    );
    f.status("exited", "DIED");
    let status = f.call(&["status", &id], 0);
    let usage = &status["data"]["run"]["attempt_usage"][0];
    assert_eq!(usage["source"], "vibe_session_meta", "{usage}");
    assert_eq!(usage["effective_model"], "provider/observed-model", "{usage}");
    assert_eq!(usage["unknown_reason"], "partial_session_meta", "{usage}");
    assert!(usage.get("cost_usd").is_none(), "{usage}");
}
