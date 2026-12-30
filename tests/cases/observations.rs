use super::*;
use std::time::{Duration, Instant};

#[test]
fn status_and_listing_identify_the_observed_attempt() {
    let f = Fixture::new();
    let id = f.launch("codex");
    let check = |launch_state: &str, accepted: u32, observed: u32| {
        let status = f.call(&["status", "--repo", ".", "--", &id], 0);
        let listing = f.call(&["ls", "--repo", "."], 0);
        for entry in [&status["data"], &listing["data"]["runs"][0]] {
            assert_eq!(entry["run"]["id"], id);
            assert_eq!(entry["run"]["launch"]["state"], launch_state);
            assert_eq!(entry["run"]["attempt"], accepted);
            assert_eq!(entry["observed_attempt"], observed);
            assert_eq!(entry["verification"], json!({"kind":"ordinary","verdict":null}));
        }
        assert!(f.record(&id).get("observed_attempt").is_none());
    };
    check("launched", 1, 1);

    f.status("exited", "COMPLETED");
    f.write_repo("src/item", "edit before resume");
    f.call(&["verify", &id, "--path", "src/"], 0);
    f.script("codex-implementer", "resume_classic", "exit 3");
    f.call(&["resume", &id, "--brief", f.root.join("brief.md").to_str().unwrap()], 0);
    assert_eq!(f.record(&id)["launch"]["attempt"], 2);
    check("pending_resume", 1, 2);
    let pending = f.call(&["verify", &id, "--path", "src/", "--check", "touch ran"], 2);
    assert!(pending["data"]["message"].as_str().unwrap().contains("pending resume"));
    assert!(!f.repo.join("ran").exists());
    assert_eq!(f.record(&id)["verifications"].as_array().unwrap().len(), 1);
    let status = f.cmd().args(["status", &id]).output().unwrap();
    assert!(status.status.success());
    let text = String::from_utf8(status.stdout).unwrap();
    assert!(text.contains("report attempt: 1\n") && text.contains("verdict for attempt 1: pass\n"), "{text}");
    assert!(text.contains("latest verdict: none\n"), "{text}");

    fs::write(f.dir(&id).join("run.pid"), "43211").unwrap();
    fs::write(f.dir(&id).join("events2.jsonl"), "{\"type\":\"thread.started\",\"thread_id\":\"native-1\"}\n").unwrap();
    fs::write(f.skills.join("status"), "state=alive pid=43211\nverdict: RUNNING\n").unwrap();
    check("launched", 2, 2);
    assert_eq!(f.call(&["ls"], 0)["data"]["verification_summary"], json!({"ordinary":{"unchecked":1}}));
}

#[test]
fn standalone_review_verifies_each_confirmed_attempt_without_paths() {
    let f = Fixture::new();
    let review = f.dispatch("codex", &["--mode", "review", "--request-id", "review-1"], 0);
    let id = review["data"]["run_id"].as_str().unwrap();
    f.status("exited", "COMPLETED");
    f.call(&["verify", id], 0);
    f.call(&["resume", id, "--brief", f.root.join("brief.md").to_str().unwrap()], 0);
    f.call(&["verify", id], 2);
    assert_eq!(f.record(id)["verifications"].as_array().unwrap().len(), 1);
    fs::write(f.skills.join("status"), "state=exited pid=43211\nverdict: COMPLETED\n").unwrap();
    f.call(&["verify", id], 0);
    let status = f.call(&["status", id], 0);
    assert_eq!(status["data"]["run"]["verifications"][1]["attempt"], 2);
    assert_eq!(status["data"]["verification"], json!({"kind":"ordinary","verdict":"pass"}));
}

#[test]
fn review_checks_wait_for_a_saved_identity_on_launch_and_resume() {
    let f = Fixture::new();
    f.write("skills/gate", "");
    let review = f.dispatch("codex", &["--mode", "review"], 0);
    let id = review["data"]["run_id"].as_str().unwrap();
    let dir = f.dir(id);
    let confirm = |state: &str, attempt: u32| {
        let pending = f.record(id);
        assert_eq!(pending["launch"]["state"], state);
        // Block the atomic write that would confirm the worker, without blocking reads.
        let temp = dir.join("run.tmp");
        fs::create_dir(&temp).unwrap();
        let args = ["verify", id, "--check", "touch verify-ran"];
        f.call(&args, 2);
        assert!(!f.repo.join("verify-ran").exists());
        assert_eq!(f.record(id), pending);
        assert_eq!(f.call(&["status", id], 0)["data"]["run"], pending);

        fs::remove_dir(temp).unwrap();
        let live = f.call(&args, 2);
        assert_eq!(live["data"]["message"], "cannot verify worker in state running");
        assert_eq!(f.record(id)["attempt"], attempt);
        assert!(!f.repo.join("verify-ran").exists());
    };

    fs::write(dir.join("thread-id"), "native-1").unwrap();
    confirm("starting", 1);

    f.status("exited", "COMPLETED");
    f.script("codex-implementer", "resume_classic", "exit 3");
    f.call(&["resume", id, "--brief", f.root.join("brief.md").to_str().unwrap()], 0);
    fs::write(dir.join("run.pid"), "43211").unwrap();
    fs::write(dir.join("events2.jsonl"), "{\"type\":\"thread.started\",\"thread_id\":\"native-1\"}\n").unwrap();
    fs::write(f.skills.join("status"), "state=alive pid=43211\nverdict: RUNNING\n").unwrap();
    confirm("pending_resume", 2);
}

#[test]
fn scoped_observations_reject_foreign_and_noncanonical_ids_before_probing() {
    let mut f = Fixture::new();
    let checkout = f.repo.clone();
    f.repo = f.root.join("foreign checkout");
    fs::create_dir(&f.repo).unwrap();
    let foreign = f.dispatch("codex", &["--name", "foreign-review", "--goal", "reviews"], 0)["data"]["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    f.repo = checkout;
    let own = f.dispatch("codex", &["--name", "own-review", "--goal", "reviews"], 0)["data"]["run_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let foreign_lock = f.dir(&foreign).join("run.lock");
    fs::remove_file(&foreign_lock).unwrap();
    let foreign_record = fs::read(f.dir(&foreign).join("run.json")).unwrap();
    f.script(
        "codex-implementer",
        "status_classic",
        "printf '%s\\n' \"${1##*/}\" >> \"$HERDER_STATE_DIR/probes\"\ncat \"$HERDER_SKILLS_DIR/status\"",
    );
    let damaged = "damaged-review";
    fs::create_dir(f.dir(damaged)).unwrap();
    fs::write(f.dir(damaged).join("run.json"), "{").unwrap();
    let not_found = json!({"ok":false,"data":{"outcome":"not_found"},"error":null});
    for command in ["status", "report", "wait"] {
        for selector in [foreign.as_str(), "foreign", "own-review", "absent", "../run", "", damaged] {
            let mut args = vec![command, "--repo", "."];
            if command == "wait" {
                args.extend(["--timeout", "1"]);
            }
            args.extend(["--", selector]);
            assert_eq!(f.call(&args, 1), not_found);
        }
    }
    assert_eq!(f.call(&["wait", "--repo", ".", "--timeout", "1", "--", &own, &foreign], 1), not_found);
    assert!(!f.state.join("probes").exists());

    let list = f.call(&["ls", "--repo", ".", "--goal", "reviews"], 0);
    let entries = list["data"]["runs"].as_array().unwrap();
    assert_eq!(entries.len(), 2, "{list}");
    assert_eq!(entries[0]["run"]["id"], own);
    assert_eq!(entries[1], json!({"outcome":"incomplete"}));
    assert_eq!(fs::read_to_string(f.state.join("probes")).unwrap(), format!("{own}\n"));
    assert!(!foreign_lock.exists());
    assert_eq!(fs::read(f.dir(&foreign).join("run.json")).unwrap(), foreign_record);
    assert!(!f.dir(damaged).join("run.lock").exists());

    assert_eq!(f.call(&["status", "own-review"], 0)["data"]["run"]["id"], own);
    assert_eq!(f.call(&["status", "--repo", ".", "--", &own], 0)["data"]["run"]["id"], own);
    assert_eq!(f.call(&["report", "--repo", ".", "--", &own], 1)["data"]["report"]["message"], "no report yet");
    fs::write(f.dir(&own).join("final.md"), "saved review").unwrap();
    assert_eq!(f.call(&["report", "--repo", ".", "--", &own], 0)["data"]["report"]["content"], "saved review");
}

#[test]
fn scoped_observation_distinguishes_a_broken_backend_from_an_absent_record() {
    let f = Fixture::new();
    fs::write(f.state.join("runs"), "not a directory").unwrap();
    let bad = f.call(&["status", "--repo", ".", "run-id"], 1);
    assert_eq!(bad["data"], Value::Null);
    assert!(bad["error"].as_str().unwrap().starts_with("cannot read Herder runs directory"));
}

#[test]
fn scoped_wait_deadline_bounds_a_hung_executor_probe() {
    let f = Fixture::new();
    let id = f.launch("codex");
    f.call(&["wait", &id, "--repo", ".", "--timeout", "0"], 2);
    f.script("codex-implementer", "status_classic", "touch \"$HERDER_STATE_DIR/probed\"\nexec sleep 8");
    let started = Instant::now();
    let waited = f.call(&["wait", "--repo", ".", "--timeout", "1", "--", &id], 1);
    assert!(started.elapsed() < Duration::from_secs(4), "took {:?}", started.elapsed());
    assert!(f.state.join("probed").exists());
    assert_eq!(waited["data"]["timed_out"], true);
    assert_eq!(waited["data"]["message"], "unknown state at timeout: inspect run evidence");
    let entry = &waited["data"]["runs"][0];
    assert_eq!(entry["id"], id);
    assert_eq!(entry["attempt"], 1);
    assert_eq!(entry["state"], "unknown");
}

#[test]
fn unscoped_wait_json_always_emits_attempt_and_timed_out() {
    let f = Fixture::new();
    let id = f.launch("codex");
    let timed_out = f.call(&["wait", &id, "--timeout", "1"], 1);
    assert_eq!(timed_out["data"]["timed_out"], true);
    assert_eq!(timed_out["data"]["runs"][0]["attempt"], 1);
    f.status("exited", "COMPLETED");
    let settled = f.call(&["wait", &id, "--timeout", "5"], 0);
    assert_eq!(settled["data"]["timed_out"], false);
    assert_eq!(settled["data"]["runs"][0]["attempt"], 1);
    assert_eq!(settled["data"]["runs"][0]["state"], "finished");
}

#[test]
fn status_json_exposes_progress() {
    let f = Fixture::new();
    let id = f.launch("codex");
    fs::write(f.dir(&id).join("events.jsonl"), "{\"type\":\"turn.started\"}\n").unwrap();
    let status = f.call(&["status", &id], 0);
    assert_eq!(status["data"]["progress"]["attempt"], 1);
    assert_eq!(status["data"]["progress"]["kind"], "turn_started");
    assert!(status["data"]["progress"]["updated_at"].is_string());
    assert!(status["data"]["progress"]["age_seconds"].is_number());
}

#[test]
fn context_reports_configured_directory_and_git_checkout_without_retargeting() {
    let f = Fixture::new();
    let branch = f.git(&["symbolic-ref", "--short", "HEAD"]);
    let head = f.git(&["rev-parse", "HEAD"]);
    let nested = f.repo.join("nested");
    fs::create_dir(&nested).unwrap();
    let read = |path: &Path| f.call(&["context", "--repo", path.to_str().unwrap()], 0)["data"].clone();
    assert_eq!(
        read(&nested),
        json!({"configured_dir":nested,"repo":f.repo,"branch":branch,"head":head,"checkout_state":"attached","state_dir":f.state})
    );
    f.git(&["switch", "--detach", "-q", &head]);
    assert_eq!(
        read(&f.repo),
        json!({"configured_dir":f.repo,"repo":f.repo,"branch":null,"head":head,"checkout_state":"detached","state_dir":f.state})
    );

    let plain = f.root.join("plain");
    fs::create_dir(&plain).unwrap();
    assert_eq!(
        read(&plain),
        json!({"configured_dir":plain,"repo":null,"branch":null,"head":null,"checkout_state":"non_git","state_dir":f.state})
    );
    assert!(Command::new("git").current_dir(&plain).args(["init", "-q", "-b", "first"]).status().unwrap().success());
    assert_eq!(
        read(&plain),
        json!({"configured_dir":plain,"repo":plain,"branch":"first","head":null,"checkout_state":"unborn","state_dir":f.state})
    );

    let broken = f.root.join("broken-gitdir");
    fs::create_dir(&broken).unwrap();
    fs::write(broken.join(".git"), "gitdir: missing\n").unwrap();
    assert_eq!(f.call(&["context", "--repo", broken.to_str().unwrap()], 1)["data"], Value::Null);
    assert_eq!(f.call(&["context", "--repo", "missing-directory"], 1)["data"], Value::Null);

    let no_git = f.cmd().env("PATH", &f.bin).args(["--json", "context", "--repo", "."]).output().unwrap();
    assert_eq!(no_git.status.code(), Some(1));
    let no_git: Value = serde_json::from_slice(&no_git.stdout).unwrap();
    assert_eq!(no_git["data"], Value::Null);
    assert!(no_git["error"].as_str().unwrap().starts_with("run Git"));
}

#[test]
fn claude_job_control_survives_a_deleted_checkout() {
    let f = Fixture::new();
    let id = f.launch("claude");
    f.agents("idle", "done", "native-session");
    fs::write(f.dir(&id).join("final.md"), "finished work").unwrap();
    fs::remove_dir_all(&f.repo).unwrap();
    let elsewhere = || {
        let mut cmd = f.cmd();
        cmd.current_dir(&f.root);
        cmd
    };
    let call = |args: &[&str], expected| Fixture::call_with(&mut elsewhere(), args, expected);

    assert_eq!(call(&["status", &id], 0)["data"]["observation"]["state"], "finished");
    assert_eq!(call(&["ls"], 0)["data"]["runs"][0]["observation"]["state"], "finished");
    let report = call(&["report", &id], 0);
    assert_eq!(report["data"]["observation"]["state"], "finished", "{report}");
    assert_eq!(report["data"]["report"]["content"], "finished work");
    assert_eq!(call(&["wait", &id, "--timeout", "1"], 0)["data"]["runs"][0]["state"], "finished");

    f.agents("busy", "working", "native-session");
    assert_eq!(call(&["stop", &id], 0)["data"]["observation"]["state"], "stopped");
    assert_eq!(fs::read_to_string(f.state.join("stop-args")).unwrap(), "stop\nabc123\n");
    let cwds = fs::read_to_string(f.state.join("job-control-cwd")).unwrap();
    assert!(cwds.contains("agents /\n") && cwds.contains("stop /\n"), "{cwds}");
    assert!(cwds.lines().all(|line| line == "agents /" || line == "stop /"), "{cwds}");
}

#[test]
fn status_tail_emits_structured_vibe_events_parsed_before_line_truncation() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let path = f.dir(&id).join("events.jsonl");
    let long_command = format!("cargo test {}", "arg-long-".repeat(200));
    let todo = json!({
        "type": "effect", "createdAt": 1798563804545_i64, "updatedAt": 1798563804744_i64,
        "detail": {
            "toolName": "vibe.todo", "kind": "todo",
            "display": {"summary": "Writing 2 todos", "settledMessage": "2 todos"},
            "input": {"action": "write", "todos": [
                {"id": "1", "content": "Read the contract", "status": "completed"},
                {"id": "2", "content": "Write the code", "status": "in_progress"},
            ]},
        },
        "state": {"status": "completed", "outputText": ""},
    });
    let shell = json!({
        "type": "effect", "createdAt": 1798563826846_i64, "updatedAt": 1798563827318_i64,
        "detail": {"toolName": "file_system.bash", "kind": "shell", "display": {"summary": long_command.clone(), "settledMessage": long_command.clone()}, "input": {"command": long_command}},
        "state": {"status": "completed", "outputText": "test result line"},
    });
    let reasoning = json!({"type": "reasoning", "text": "Checking the diff\nsecond line", "summary": []});
    let hook =
        json!({"type": "checkpoint", "kind": "hook_run", "message": "Hook builtin:session_start_context continued"});
    let notice =
        json!({"type": "notice", "level": "info", "message": "Running hooks", "detail": {"kind": "hook_run_started"}});
    let lines =
        [hook, notice, todo, shell, reasoning].iter().map(Value::to_string).collect::<Vec<_>>().join("\n") + "\n";
    fs::write(&path, lines).unwrap();

    let status = f.call(&["status", &id, "--tail", "10"], 0);
    let tail = &status["data"]["tail"];
    // Raw lines stay truncated at 500 chars as before.
    assert!(tail["lines"].as_array().unwrap().iter().any(|line| line.as_str().unwrap().contains("...[+")));
    // Structured events parse the full JSONL line before the 500-character line truncation.
    let events = tail["events"].as_array().unwrap();
    assert_eq!(events.len(), 3, "{tail}");
    assert_eq!(events[0]["kind"], "todo");
    assert_eq!(events[0]["name"], "todo");
    assert_eq!(events[0]["summary"], "2 todos");
    assert!(events[0]["detail"].as_str().unwrap().contains("[x] Read the contract"), "{events:?}");
    assert!(events[0]["detail"].as_str().unwrap().contains("[~] Write the code"), "{events:?}");
    assert_eq!(events[0]["status"], "ok");
    assert_eq!(events[0]["duration_ms"], 199);
    assert!(events[0]["ts"].as_str().unwrap().ends_with('Z'));
    assert_eq!(events[1]["kind"], "tool");
    assert_eq!(events[1]["name"], "bash");
    // The summary is single-line and capped at 240 chars even though the raw JSONL line exceeds 1 KB.
    let summary = events[1]["summary"].as_str().unwrap();
    assert_eq!(summary.chars().count(), 240, "{summary}");
    assert!(summary.starts_with("cargo test arg-long-"), "{summary}");
    assert!(summary.ends_with('…'), "{summary}");
    assert!(events[1]["detail"].as_str().unwrap().contains("test result line"));
    assert_eq!(events[2]["kind"], "think");
    assert_eq!(events[2]["name"], "thinking");
    assert_eq!(events[2]["summary"], "Checking the diff");
    // Hook checkpoints and notices are counted separately, never crowding out real work.
    assert_eq!(tail["hooks_hidden"], 2, "{tail}");
}

#[test]
fn status_tail_hides_hook_spam_so_real_tool_calls_survive_the_budget() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let path = f.dir(&id).join("events.jsonl");
    let mut lines: Vec<String> = (0..200)
        .map(|index| json!({"type": "checkpoint", "kind": "hook_run", "message": format!("hook {index}")}).to_string())
        .collect();
    for index in 0..3 {
        lines.push(
            json!({
                "type": "effect", "detail": {"kind": "shell", "display": {"settledMessage": format!("git status #{index}")}},
                "state": {"status": "completed"},
            })
            .to_string(),
        );
    }
    fs::write(&path, lines.join("\n") + "\n").unwrap();
    let status = f.call(&["status", &id, "--tail", "2"], 0);
    let tail = &status["data"]["tail"];
    // Only the newest two meaningful events stay in the budget; hooks never displace them.
    let events = tail["events"].as_array().unwrap();
    assert_eq!(events.len(), 2, "{tail}");
    assert_eq!(events[0]["summary"], "git status #1");
    assert_eq!(events[1]["summary"], "git status #2");
    assert_eq!(tail["hooks_hidden"], 200, "{tail}");
}

/// Hooks placed after and between real tools never displace them from the budget.
#[test]
fn status_tail_keeps_real_tools_when_hooks_follow_and_interleave_them() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let path = f.dir(&id).join("events.jsonl");
    let hook = |index: usize| {
        json!({"type": "checkpoint", "kind": "hook_run", "message": format!("hook {index}")}).to_string()
    };
    let tool = |index: usize| {
        json!({
            "type": "effect", "detail": {"kind": "shell", "display": {"settledMessage": format!("git status #{index}")}},
            "state": {"status": "completed"},
        })
        .to_string()
    };
    let lines = [tool(0), hook(0), hook(1), tool(1), hook(2), tool(2), hook(3), hook(4)];
    fs::write(&path, lines.join("\n") + "\n").unwrap();
    let status = f.call(&["status", &id, "--tail", "2"], 0);
    let tail = &status["data"]["tail"];
    let events = tail["events"].as_array().unwrap();
    assert_eq!(events.len(), 2, "{tail}");
    assert_eq!(events[0]["summary"], "git status #1");
    assert_eq!(events[1]["summary"], "git status #2");
    assert_eq!(tail["hooks_hidden"], 5, "{tail}");
}

/// Agy nests its result outcome; the tail reads `.result.{status,error,response}`.
#[test]
fn status_tail_parses_agy_nested_result_events() {
    let f = Fixture::new();
    let id = f.dispatch("agy", &["--model", "gemini-4-neon-high"], 0)["data"]["run_id"].as_str().unwrap().to_owned();
    let path = f.dir(&id).join("events.jsonl");
    let lines = [
        json!({"event": "step_update", "step_update": {"step_index": 2, "state": "DONE", "step_type": "tool", "tool_name": "read_file", "duration_seconds": 0.034, "tool_info": {"name": "read_file", "parameters": {"Path": "/repo/src/a.py"}, "output": "5 lines"}}}),
        json!({"event": "step_update", "step_update": {"step_index": 3, "state": "ERROR", "step_type": "tool", "tool_name": "run_command", "duration_seconds": 0.588, "tool_info": {"name": "run_command", "parameters": {"CommandLine": "touch probe.txt"}, "error": {"type": "TOOL_ERROR", "message": "user denied permission"}}}}),
        json!({"event": "result", "timestamp": "2026-12-29T10:00:00Z",
            "result": {"status": "SUCCESS", "response": "Report header\nmore detail", "error": null}}),
        json!({"event": "result", "result": {"status": "SUCCESS", "response": "nonempty reply", "denied_actions": [{"action": "command", "display_name": "Bash"}]}}),
        json!({"event": "result", "result": {"status": "SUCCESS", "response": "reply with unlabeled denial", "denied_actions": [{}]}}),
        json!({"event": "result", "result": {"status": "SUCCESS", "response": ""}}),
        json!({"event": "result", "result": {"status": "ERROR", "error": "interrupted", "response": null}}),
        json!({"event": "result", "result": {"error": "statusless failure"}}),
        json!({"event": "result", "result": {"response": "statusless reply"}}),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    fs::write(&path, lines).unwrap();
    let status = f.call(&["status", &id, "--tail", "10"], 0);
    let events = status["data"]["tail"]["events"].as_array().unwrap();
    let read_step = events.iter().find(|event| event["name"] == "read_file").expect("{status}");
    assert_eq!(read_step["kind"], "tool");
    assert_eq!(read_step["summary"], "/repo/src/a.py");
    assert_eq!(read_step["status"], "ok");
    assert_eq!(read_step["duration_ms"], json!(34));
    let denied_step = events.iter().find(|event| event["name"] == "run_command").expect("{status}");
    assert_eq!(denied_step["kind"], "error");
    assert_eq!(denied_step["status"], "error");
    assert_eq!(denied_step["summary"], "user denied permission");
    let success = events.iter().find(|event| event["summary"] == "Report header").expect("{status}");
    assert_eq!(success["kind"], "lifecycle");
    assert_eq!(success["name"], "result");
    assert_eq!(success["status"], "ok");
    assert_eq!(success["detail"], "Report header\nmore detail");
    let denied_result = events.iter().find(|event| event["summary"] == "denied actions: Bash").expect("{status}");
    assert_eq!(denied_result["kind"], "error");
    assert_eq!(denied_result["status"], "error");
    let unlabeled_denied = events.iter().find(|event| event["summary"] == "denied actions").expect("{status}");
    assert_eq!(unlabeled_denied["kind"], "error");
    assert_eq!(unlabeled_denied["status"], "error");
    let empty_result = events.iter().find(|event| event["summary"] == "empty response").expect("{status}");
    assert_eq!(empty_result["kind"], "error");
    assert_eq!(empty_result["status"], "error");
    let failure = events.iter().find(|event| event["summary"] == "interrupted").expect("{status}");
    assert_eq!(failure["kind"], "error");
    assert_eq!(failure["status"], "error");
    let statusless = events.iter().find(|event| event["summary"] == "statusless failure").expect("{status}");
    assert_eq!(statusless["kind"], "error");
    assert_eq!(statusless["status"], "error");
    let statusless_reply = events.iter().find(|event| event["summary"] == "statusless reply").expect("{status}");
    assert_eq!(statusless_reply["kind"], "error");
    assert_eq!(statusless_reply["status"], "error");
    assert!(failure.get("detail").is_none(), "{failure}");
}

#[test]
fn status_tail_parses_codex_item_completed_commands() {
    let f = Fixture::new();
    let id = f.launch("codex");
    let path = f.dir(&id).join("events.jsonl");
    let body = [
        json!({"type": "thread.started", "thread_id": "t-1"}),
        json!({"type": "item.started", "item": {"id": "item_1", "type": "command_execution", "command": "cargo build", "status": "in_progress"}}),
        json!({"type": "item.completed", "item": {"id": "item_1", "type": "command_execution", "command": "cargo build", "aggregated_output": "compiling", "exit_code": 0, "status": "completed"}}),
        json!({"type": "item.completed", "item": {"id": "item_2", "type": "command_execution", "command": "false", "aggregated_output": "", "exit_code": 1}}),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    fs::write(&path, body).unwrap();
    let status = f.call(&["status", &id, "--tail", "10"], 0);
    let events = status["data"]["tail"]["events"].as_array().unwrap();
    let completed = events.iter().find(|event| event["summary"] == "cargo build" && event["status"] == "ok").unwrap();
    assert_eq!(completed["kind"], "tool");
    assert_eq!(completed["name"], "command");
    assert!(completed["detail"].as_str().unwrap().contains("compiling"));
    let failed = events.iter().find(|event| event["summary"] == "false").unwrap();
    assert_eq!(failed["status"], "error");
    // Unknown or non-JSON lines never break the tail.
    assert!(events.iter().any(|event| event["kind"] == "lifecycle" && event["name"] == "thread_started"));
}

#[test]
fn status_progress_skips_vibe_hook_checkpoints_and_names_real_work() {
    let f = Fixture::new();
    let id = f.launch("vibe");
    let path = f.dir(&id).join("events.jsonl");
    let lines = [
        json!({"type": "effect", "detail": {"kind": "shell", "display": {"summary": "ls"}}, "state": {"status": "completed"}}),
        json!({"type": "checkpoint", "kind": "hook_run", "message": "Hook builtin:session_start_context continued"}),
        json!({"type": "notice", "level": "info", "message": "Running hooks"}),
    ]
    .iter()
    .map(Value::to_string)
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    fs::write(&path, lines).unwrap();
    let status = f.call(&["status", &id], 0);
    // The latest meaningful kind is the real tool, not the trailing hook checkpoint.
    assert_eq!(status["data"]["progress"]["kind"], "bash", "{status}");
    // Reasoning reports "thinking".
    fs::write(&path, json!({"type": "reasoning", "text": "thinking about it", "summary": []}).to_string() + "\n")
        .unwrap();
    let status = f.call(&["status", &id], 0);
    assert_eq!(status["data"]["progress"]["kind"], "thinking", "{status}");
    // An unrecognized/unmapped effect kind falls back to "tool".
    fs::write(
        &path,
        json!({"type": "effect", "detail": {"kind": "surprise"}, "state": {"status": "completed"}}).to_string() + "\n",
    )
    .unwrap();
    let status = f.call(&["status", &id], 0);
    assert_eq!(status["data"]["progress"]["kind"], "tool", "{status}");
}
