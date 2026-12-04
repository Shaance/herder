use super::*;

#[test]
fn a4_scope_includes_committed_staged_unstaged_and_untracked_paths() {
    let f = Fixture::new();
    let id = f.launch("codex");
    fs::write(f.repo.join("committed"), "committed").unwrap();
    f.git(&["add", "committed"]);
    f.git(&["commit", "-qm", "worker change"]);
    f.status("exited", "COMPLETED");
    let verified = f.call(&["verify", &id, "--path", "nothing/"], 1);
    assert!(verified["data"]["run"]["verifications"][0]["checks"].to_string().contains("committed"));
    fs::write(f.repo.join("staged"), "staged").unwrap();
    f.git(&["add", "staged"]);
    fs::write(f.repo.join("untracked\nfile"), "untracked").unwrap();
    fs::remove_file(f.repo.join("committed")).unwrap();
    let verified = f.call(&["verify", &id, "--path", "committed"], 1);
    let checks = verified["data"]["run"]["verifications"][1]["checks"].to_string();
    assert!(checks.contains("staged") && checks.contains("untracked"));
    f.call(&["verify", &id, "--path", "committed", "--path", "staged", "--path", "untracked\nfile"], 0);
    let mut old = f.record(&id);
    old.as_object_mut().unwrap().remove("baseline_commit");
    fs::write(f.dir(&id).join("run.json"), old.to_string()).unwrap();
    assert!(f.call(&["verify", &id, "--path", ""], 1).to_string().contains("no dispatch baseline"));
}

#[test]
fn a5_current_attempt_does_not_inherit_previous_verdict() {
    let f = Fixture::new();
    let id = f.launch("codex");
    f.status("exited", "COMPLETED");
    f.write_repo("src/worker.rs", "worker edit");
    f.call(&["verify", &id, "--path", "src/"], 0);
    f.status("exited", "COMPLETED");
    f.call(&["resume", &id, "--brief", f.root.join("brief.md").to_str().unwrap()], 0);
    let status = f.cmd().args(["status", &id]).output().unwrap();
    assert!(String::from_utf8_lossy(&status.stdout).contains("latest verdict: none"));
    assert_eq!(f.record(&id)["verifications"][0]["attempt"], 1);
}

#[test]
fn a7_queries_timeout_but_existing_reports_remain_readable() {
    std::thread::scope(|scope| {
        for (executor, suffix) in [("codex", "classic"), ("vibe", "vibe"), ("claude", "")] {
            for command in ["status", "report", "ls"] {
                scope.spawn(move || {
                    let f = Fixture::new();
                    let id = f.launch(executor);
                    let stalled = "echo query-entered; sleep 60 & wait";
                    if executor == "claude" {
                        f.executable(&f.bin.join("claude"), stalled);
                    } else {
                        f.script(&format!("{executor}-implementer"), &format!("status_{suffix}"), stalled);
                    }
                    fs::write(f.dir(&id).join("final.md"), "existing report").unwrap();
                    let result = f.call(&if command == "ls" { vec![command] } else { vec![command, &id] }, 0);
                    let data = if command == "ls" { &result["data"]["runs"][0] } else { &result["data"] };
                    assert_eq!(data["observation"]["state"], "unknown", "{executor} {command}: {data}");
                    assert!(data["observation"]["evidence"].as_str().unwrap().contains("timed out"));
                    assert!(data["observation"]["evidence"].as_str().unwrap().contains("query-entered"));
                    if command == "report" {
                        assert_eq!(data["report"]["content"], "existing report");
                    }
                });
            }
        }
    });
}

#[test]
fn a8_stop_waits_or_reports_stop_sent_without_failure() {
    for delayed in [true, false] {
        let f = Fixture::new();
        let id = f.launch("codex");
        fs::write(f.skills.join("ps"), format!("codex -o {}\n", f.dir(&id).join("final.md").display())).unwrap();
        f.executable(&f.bin.join("kill"), "touch \"$HERDER_STATE_DIR/signalled\"");
        if delayed {
            f.executable(
                &f.bin.join("ps"),
                r#"case "$1" in
-p) printf 'S Sat Nov 28 16:00:01 2026 '; cat "$HERDER_SKILLS_DIR/ps";;
-Ao)
    if grep -q '^state=alive' "$HERDER_SKILLS_DIR/status"; then
        echo '43210 1 43210 S Sat Nov 28 16:00:01 2026'
    fi
    if test -f "$HERDER_STATE_DIR/signalled"; then
        printf 'state=exited pid=43210\nverdict: STOPPED\n' > "$HERDER_SKILLS_DIR/status"
    fi;;
*) exit 90;;
esac"#,
            );
        }
        let stopped = f.call(&["stop", &id], 0);
        assert_eq!(stopped["data"]["observation"]["state"], if delayed { "stopped" } else { "running" });
        if !delayed {
            assert!(stopped["data"]["observation"]["evidence"].as_str().unwrap().contains("stop sent"));
            f.status("exited", "DIED");
            assert_eq!(f.call(&["status", &id], 0)["data"]["observation"]["state"], "stopped");
        }
    }
}

#[test]
fn a9_claude_report_does_not_establish_terminal_success() {
    let f = Fixture::new();
    let id = f.launch("claude");
    fs::write(f.dir(&id).join("final.md"), "partial report").unwrap();
    for (state, expected) in [("working", "running"), ("failed", "failed"), ("done", "finished")] {
        f.agents("idle", state, "native-session");
        let report = f.call(&["report", &id], 0);
        assert_eq!(report["data"]["observation"]["state"], expected);
        assert_eq!(report["data"]["report"]["content"], "partial report");
    }
}

#[test]
fn claude_releases_after_hook_and_settlement_without_a_reader_then_resumes() {
    use std::{
        os::unix::fs::MetadataExt,
        thread,
        time::{Duration, Instant},
    };

    let f = Fixture::new();
    let profile = f.root.join("claude-profile");
    f.executable(
        &f.bin.join("ps"),
        r#"touch "$HERDER_STATE_DIR/exit-checked"
if test -f "$HERDER_STATE_DIR/worker-exited"; then exit 1; fi
printf '%s\n' "$2""#,
    );
    let job = profile.join("jobs/abc123/state.json");
    let session = profile.join("sessions/43209.json");
    for path in [&job, &session] {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
    }
    let mut job_record = json!({
        "sessionId": "native-session", "cwd": f.repo, "state": "working",
        "updatedAt": "2026-12-01T15:00:00.000Z", "children": null,
        "inFlight": {"tasks": 0, "queued": 0, "kinds": []}
    });
    fs::write(&job, job_record.to_string()).unwrap();
    let report = json!({
        "last_assistant_message": "first report", "session_id": "native-session",
        "background_tasks": [], "session_crons": []
    });
    fs::write(f.skills.join("replies"), format!("{report}\n")).unwrap();
    // The native launch stub calls the hook synchronously while dispatch holds the run lock.
    let result = f.dispatch("claude", &["--profile", profile.to_str().unwrap()], 0);
    let id = result["data"]["run_id"].as_str().unwrap();
    let report = f.dir(id).join("final.md");
    let original = fs::metadata(&report).unwrap();
    assert_eq!(fs::read_to_string(&report).unwrap(), "first report");

    let mut listed = json!([{
        "id": "abc123", "kind": "background", "sessionId": "native-session",
        "cwd": f.repo, "status": "busy", "state": "done", "pid": 43209
    }]);
    let mut live = json!({
        "pid": 43209, "jobId": "abc123", "sessionId": "native-session", "cwd": f.repo,
        "status": "busy", "startedAt": 1000, "statusUpdatedAt": 1500
    });
    let listing_path = f.skills.join("agents.json");
    fs::write(&listing_path, listed.to_string()).unwrap();
    fs::write(&session, live.to_string()).unwrap();
    let transient_query = r#"if test -f "$HERDER_STATE_DIR/fail-listing-once"; then
        rm "$HERDER_STATE_DIR/fail-listing-once"
        touch "$HERDER_STATE_DIR/listing-failed"
        exit 75
    fi
    cat "$HERDER_SKILLS_DIR/agents.json"
    touch "$HERDER_STATE_DIR/listing-queried";;"#;
    let stub = stub_body(&f.bin.join("claude"));
    let script =
        fs::read_to_string(&stub).unwrap().replace("cat \"$HERDER_SKILLS_DIR/agents.json\";;", transient_query);
    fs::write(&stub, script).unwrap();
    job_record["state"] = json!("done");
    fs::write(&job, job_record.to_string()).unwrap();
    let wait_for = |path: &Path| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.exists() {
            assert!(Instant::now() < deadline, "missing {}", path.display());
            thread::sleep(Duration::from_millis(20));
        }
    };
    // The cheap job record is already done, but the live registry is still busy.
    thread::sleep(Duration::from_millis(600));
    assert!(!f.state.join("listing-queried").exists());
    assert!(!f.state.join("stops").exists());
    fs::write(f.state.join("fail-listing-once"), "").unwrap();

    listed[0]["status"] = json!("idle");
    live["status"] = json!("idle");
    fs::write(
        f.skills.join("stopped.json"),
        json!([{"id": "abc123", "kind": "background", "sessionId": "native-session",
            "cwd": f.repo, "status": null, "state": "done"}])
        .to_string(),
    )
    .unwrap();
    fs::write(&session, live.to_string()).unwrap();
    fs::write(f.skills.join("agents-next.json"), listed.to_string()).unwrap();
    fs::rename(f.skills.join("agents-next.json"), &listing_path).unwrap();

    wait_for(&f.state.join("listing-failed"));
    wait_for(&f.state.join("stops"));
    wait_for(&f.state.join("exit-checked"));
    let before_resume = f.record(id)["launch"]["native"].clone();
    let wait = f.cmd().args(["wait", id, "--timeout", "1"]).output().unwrap();
    f.write_repo("src/worker.rs", "worker edit");
    let verify = f.cmd().args(["verify", id, "--path", "src/", "--check", "true"]).output().unwrap();
    let status = f.call(&["status", id], 0);
    let reported = f.call(&["report", id], 0);
    fs::write(f.state.join("resume-repo"), f.repo.to_str().unwrap()).unwrap();
    let mut resume = f
        .cmd()
        .args(["resume", id, "--brief", f.root.join("brief.md").to_str().unwrap()])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    thread::sleep(Duration::from_millis(2300));
    let resume_waited = resume.try_wait().unwrap().is_none();
    fs::write(f.state.join("worker-exited"), "").unwrap();
    let resume = resume.wait_with_output().unwrap();
    assert_eq!(
        (wait.status.code(), verify.status.code(), resume.status.code(), resume_waited),
        (Some(0), Some(0), Some(0), true),
        "wait: {}\nverify: {}\nresume: {}",
        String::from_utf8_lossy(&wait.stdout),
        String::from_utf8_lossy(&verify.stdout),
        String::from_utf8_lossy(&resume.stderr)
    );
    assert_eq!(status["data"]["observation"]["state"], "finished");
    assert_eq!(reported["data"]["report"]["content"], "first report");
    assert_eq!(f.record(id)["attempt"], 2);
    assert_eq!(f.record(id)["launch"]["native"], before_resume);
    assert_eq!(fs::read_to_string(f.dir(id).join("final2.md")).unwrap(), "attempt 2\n");
    assert_eq!(fs::read_to_string(&report).unwrap(), "first report");

    // A delayed trigger from attempt one cannot release the resumed worker.
    fs::write(&listing_path, listed.to_string()).unwrap();
    f.call(
        &["claude-release", f.dir(id).to_str().unwrap(), "1", &original.ino().to_string(), "native-session", "0"],
        0,
    );
    assert_eq!(fs::read_to_string(f.state.join("stops")).unwrap(), "abc123\n");
    assert_eq!(fs::read_to_string(f.state.join("stop-profile")).unwrap().trim(), profile.to_str().unwrap());
}
