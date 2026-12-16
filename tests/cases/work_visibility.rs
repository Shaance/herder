use super::*;
use std::time::{Duration, SystemTime};

fn work_fixture() -> Fixture {
    let f = Fixture::new();
    fs::write(f.skills.join(".herder-passive-status-v1"), "").unwrap();
    f
}

fn work(f: &Fixture, args: &[&str], expected: i32) -> Value {
    let mut command = vec!["work"];
    command.extend_from_slice(args);
    command.extend(["--repo", "."]);
    f.call(&command, expected)
}

#[test]
fn assignment_is_local_to_the_checkout_and_refuses_a_stale_link() {
    let mut f = work_fixture();
    let goal = "release";
    let show = ["show", goal];
    let missing = &work(&f, &show, 0)["data"];
    assert_eq!(missing["revision"], 0);
    assert!(missing["assignment"].is_null(), "{missing}");
    assert_eq!(missing["runs"], json!([]));
    assert_eq!(missing["next_action"], json!({"kind":"assign","owner":null}));

    work(&f, &["assign", goal, "--task", "prepare first candidate", "--owner", "coordinator"], 0);
    let ready = &work(&f, &show, 0)["data"];
    assert_eq!(ready["revision"], 1);
    assert_eq!(ready["assignment"]["task"], "prepare first candidate");
    assert_eq!(ready["assignment"]["owner"], "coordinator");
    assert!(ready["assignment"]["link"].is_null());
    assert_eq!(ready["runs"], json!([]));
    assert_eq!(ready["next_action"], json!({"kind":"dispatch","owner":"coordinator"}));

    let dispatch = f.dispatch("codex", &["--goal", goal], 0);
    let id = dispatch["data"]["run_id"].as_str().unwrap();
    let unlinked = &work(&f, &show, 0)["data"];
    assert_eq!(unlinked["assignment"]["link"], Value::Null);
    assert_eq!(unlinked["runs"][0]["id"], id);
    assert_eq!(unlinked["runs"][0]["observation"]["state"], "running");
    assert_eq!(unlinked["next_action"], json!({"kind":"inspect","owner":null}));

    f.status("exited", "COMPLETED");
    let finished = &work(&f, &show, 0)["data"];
    assert_eq!(finished["assignment"]["link"], Value::Null);
    assert_eq!(finished["runs"][0]["id"], id);
    assert_eq!(finished["runs"][0]["observation"]["state"], "finished");
    assert_eq!(finished["next_action"], json!({"kind":"inspect","owner":null}));

    work(&f, &["assign", goal, "--task", "review second candidate", "--owner", "reviewer", "--revision", "1"], 0);
    work(&f, &["link", goal, "--revision", "1", "--run", id, "--attempt", "1"], 1);
    let latest = &work(&f, &show, 0)["data"];
    assert_eq!(latest["revision"], 2);
    assert_eq!(latest["assignment"]["task"], "review second candidate");
    assert_eq!(latest["assignment"]["owner"], "reviewer");
    assert!(latest["assignment"]["link"].is_null());
    assert_eq!(latest["runs"][0]["id"], id);
    work(&f, &["clear", goal, "--revision", "2"], 0);
    work(&f, &["assign", goal, "--task", "stale assignment", "--owner", "reviewer"], 1);
    let cleared = &work(&f, &show, 0)["data"];
    assert_eq!(cleared["revision"], 3);
    assert_eq!(cleared["assignment"], Value::Null);
    assert_eq!(cleared["runs"][0]["id"], id);
    assert_eq!(cleared["next_action"], json!({"kind":"none","owner":null}));
    assert!(f.git(&["status", "--porcelain", "--untracked-files=all"]).is_empty());

    f.repo = f.root.join("another checkout");
    fs::create_dir(&f.repo).unwrap();
    f.git(&["init", "-q"]);
    f.git(&["commit", "--allow-empty", "-qm", "baseline"]);
    let other = &work(&f, &show, 0)["data"];
    assert_eq!(other["revision"], 0);
    assert!(other["assignment"].is_null());
    assert_eq!(other["runs"], json!([]));
}

#[test]
fn linked_run_and_executor_confirmation_are_independent() {
    let f = work_fixture();
    let goal = "release";
    let show = ["show", goal];
    work(&f, &["assign", goal, "--task", "check the candidate", "--owner", "coordinator"], 0);
    fs::write(f.skills.join("gate"), "").unwrap();
    let dispatch = f.dispatch("codex", &["--goal", goal], 0);
    let id = dispatch["data"]["run_id"].as_str().unwrap();
    let link = |revision, code| work(&f, &["link", goal, "--revision", revision, "--run", id, "--attempt", "1"], code);
    let first_link = link("1", 0);
    assert_eq!(link("1", 0), first_link);
    assert_eq!(link("2", 0), first_link);

    let linked = &work(&f, &show, 0)["data"];
    assert_eq!(linked["assignment"]["link"]["run_id"], id);
    assert_eq!(linked["assignment"]["link"]["attempt"], 1);
    assert_eq!(linked["assignment"]["link_status"], "current");
    assert!(linked["assignment"]["ready_to_link_seconds"].as_u64().is_some(), "{linked}");
    assert_eq!(linked["runs"][0]["dispatch_confirmed"], false);
    assert_eq!(linked["runs"][0]["observation"], json!({"state":"unknown","cause":"unconfirmed"}));
    assert_eq!(linked["next_action"], json!({"kind":"confirm","owner":null}));
    let update = |expected| {
        work(&f, &["update", id, "--attempt", "1", "--actor", "worker", "--step", "reviewing the candidate"], expected)
    };
    update(1);

    let run_dir = f.dir(id);
    let manifest = run_dir.join("run.json");
    let before = fs::read(&manifest).unwrap();
    let modified = fs::metadata(&manifest).unwrap().modified().unwrap();
    fs::write(run_dir.join("thread-id"), "native-1").unwrap();
    let confirmed = &work(&f, &show, 0)["data"];
    assert_eq!(confirmed["revision"], linked["revision"]);
    assert_eq!(confirmed["assignment"]["link"], linked["assignment"]["link"]);
    assert_eq!(confirmed["runs"][0]["dispatch_confirmed"], true);
    assert_eq!(confirmed["runs"][0]["observation"]["state"], "running");
    assert_eq!(confirmed["next_action"], json!({"kind":"none","owner":null}));
    update(0);
    assert_eq!(work(&f, &show, 0)["data"]["runs"][0]["step"]["text"], "reviewing the candidate");
    assert_eq!(fs::read(&manifest).unwrap(), before);
    assert_eq!(fs::metadata(&manifest).unwrap().modified().unwrap(), modified);

    let lock = run_dir.join("run.lock");
    fs::remove_file(&lock).unwrap();
    let unprobed = &work(&f, &show, 0)["data"]["runs"][0];
    assert_eq!(unprobed["dispatch_confirmed"], false);
    assert_eq!(unprobed["observation"], Value::Null);
    assert!(!lock.exists());
    assert_eq!(fs::read(&manifest).unwrap(), before);

    let reconciled = f.call(&["status", "--repo", ".", id], 0);
    assert_eq!(reconciled["data"]["run"]["launch"]["native"]["thread_id"], "native-1");
    assert!(lock.exists());
    assert_eq!(f.record(id)["launch"]["state"], "launched");

    work(&f, &["assign", goal, "--task", "different review", "--owner", "review lead", "--revision", "2"], 0);
    let stale_retry = link("1", 1);
    let error = stale_retry["error"].as_str().unwrap();
    assert!(error.contains("revision conflict") && error.contains("review lead"), "{error}");
    let replaced = &work(&f, &show, 0)["data"];
    assert_eq!(replaced["revision"], 3);
    assert!(replaced["assignment"]["link"].is_null());
}

#[test]
fn work_distinguishes_current_unconfirmed_and_previous_attempt_activity() {
    let f = work_fixture();
    let goal = "release";
    let show = ["show", goal];
    let dispatch = f.dispatch("codex", &["--goal", goal], 0);
    let id = dispatch["data"]["run_id"].as_str().unwrap();
    let run_dir = f.dir(id);
    let update = |attempt, option, text, expected| {
        work(&f, &["update", id, "--attempt", attempt, "--actor", "worker", option, text], expected)
    };

    work(
        &f,
        &[
            "update",
            id,
            "--attempt",
            "1",
            "--actor",
            "worker",
            "--blocked",
            "waiting for review",
            "--needs",
            "review lead",
        ],
        0,
    );
    let events = run_dir.join("events.jsonl");
    fs::write(
        &events,
        concat!(r#"{"type":"item.started","item":{"type":"command_execution","command":"PRIVATE COMMAND"}}"#, "\n"),
    )
    .unwrap();
    let an_hour_ago = SystemTime::now() - Duration::from_secs(3600);
    fs::OpenOptions::new().write(true).open(&events).unwrap().set_modified(an_hour_ago).unwrap();
    fs::write(run_dir.join("final.md"), "PRIVATE REPORT").unwrap();
    work(&f, &["assign", goal, "--task", "check the candidate", "--owner", "coordinator"], 0);
    work(&f, &["link", goal, "--revision", "1", "--run", id, "--attempt", "1"], 0);
    let first_result = work(&f, &show, 0);
    let first = &first_result["data"]["runs"][0];
    assert_eq!(first["step"]["kind"], "blocked");
    assert_eq!(first["step"]["text"], "waiting for review");
    assert_eq!(first["step"]["attempt"], 1);
    assert_eq!(first["step"]["freshness"], "current");
    assert_eq!(first["step"]["needs"], "review lead");
    assert_eq!(first["step"]["block"]["started_at"], first["step"]["updated_at"]);
    assert!(first["step"]["block"]["ended_at"].is_null());
    assert!(first["step"]["blocked_seconds"].as_u64().is_some(), "{first}");
    assert_eq!(first["observation"]["state"], "running");
    assert_eq!(first["progress"]["kind"], "command_started");
    assert!(first["progress"]["age_seconds"].as_u64().unwrap() >= 3600, "{first}");
    assert_eq!(first_result["data"]["next_action"], json!({"kind":"unblock","owner":"review lead"}));
    assert!(!first_result.to_string().contains("PRIVATE"));

    fs::write(f.skills.join("query-fail"), "").unwrap();
    let unconfirmed = &work(&f, &show, 0)["data"];
    let step = &unconfirmed["runs"][0]["step"];
    assert_eq!(step["freshness"], "unconfirmed");
    assert!(step["blocked_seconds"].is_null());
    assert_eq!(unconfirmed["next_action"], json!({"kind":"inspect","owner":null}));
    fs::remove_file(f.skills.join("query-fail")).unwrap();

    f.status("exited", "COMPLETED");
    let terminal = &work(&f, &show, 0)["data"];
    assert_eq!(terminal["next_action"], json!({"kind":"assign","owner":null}));
    assert!(terminal["runs"][0]["step"].is_null());
    assert_eq!(terminal["runs"][0]["previous_step"]["text"], "waiting for review");
    assert!(terminal["runs"][0]["previous_step"]["blocked_seconds"].is_null());
    f.script("codex-implementer", "resume_classic", "exit 3");
    f.call(&["resume", id, "--brief", f.root.join("brief.md").to_str().unwrap()], 0);
    let stale = update("1", "--step", "late attempt one update", 1);
    assert!(stale["error"].as_str().unwrap().contains("attempt conflict"), "{stale}");
    let second = &work(&f, &show, 0)["data"];
    assert_eq!(second["assignment"]["link_status"], "superseded");
    assert_eq!(second["next_action"], json!({"kind":"reconcile","owner":null}));
    let run = &second["runs"][0];
    assert_eq!(run["attempt"], 2);
    assert!(run["step"].is_null(), "{run}");
    assert_eq!(run["previous_step"]["attempt"], 1);
    assert_eq!(run["previous_step"]["text"], "waiting for review");
    assert_eq!(run["previous_step"]["freshness"], "historical");
    assert_eq!(run["progress"]["attempt"], 2);
    assert_eq!(run["progress"]["kind"], "no_progress_observed");
    assert!(run["progress"].get("age_seconds").is_none(), "{run}");
    assert!(run["progress"].get("updated_at").is_none(), "{run}");

    fs::write(run_dir.join("run.pid"), "43211").unwrap();
    fs::write(f.skills.join("status"), "state=alive pid=43211\nverdict: RUNNING\n").unwrap();
    assert_eq!(fs::read_to_string(run_dir.join("thread-id")).unwrap().trim(), "native-1");
    update("2", "--step", "waiting for the new attempt", 1);
    fs::write(run_dir.join("events2.jsonl"), "{\"type\":\"thread.started\",\"thread_id\":\"native-1\"}\n").unwrap();
    let blocker = update("2", "--blocked", "waiting for a test result", 0);
    assert_eq!(f.record(id)["launch"]["state"], "pending_resume");
    let status_before = f.call(&["status", "--repo", ".", id], 0);
    let list_before = f.call(&["ls", "--repo", ".", "--goal", goal], 0);
    update("2", "--step", "checking the new candidate", 0);
    let current = &work(&f, &show, 0)["data"]["runs"][0];
    assert_eq!(current["step"]["attempt"], 2);
    assert_eq!(current["step"]["kind"], "step");
    assert_eq!(current["step"]["text"], "checking the new candidate");
    assert_eq!(current["step"]["actor"], "worker");
    assert!(current["step"]["age_seconds"].as_u64().is_some(), "{current}");
    assert_eq!(current["step"]["block"]["started_at"], blocker["data"]["updated_at"]);
    assert_eq!(current["step"]["block"]["ended_at"], current["step"]["updated_at"]);
    assert!(current["step"]["blocked_seconds"].as_u64().is_some(), "{current}");
    assert_eq!(current["progress"]["kind"], "session_opened");
    assert_eq!(f.call(&["status", "--repo", ".", id], 0), status_before);
    assert_eq!(f.call(&["ls", "--repo", ".", "--goal", goal], 0), list_before);

    fs::write(f.skills.join("status"), "state=exited pid=43211\nverdict: COMPLETED\nPRIVATE DIAGNOSTIC\n").unwrap();
    let status = f.call(&["status", "--repo", ".", id], 0);
    assert!(status["data"]["observation"]["evidence"].as_str().unwrap().contains("PRIVATE DIAGNOSTIC"));
    let finished = work(&f, &show, 0);
    assert_eq!(finished["data"]["runs"][0]["observation"]["state"], "finished");
    assert!(!finished.to_string().contains("PRIVATE DIAGNOSTIC"));
}

#[test]
fn native_blocked_state_and_unavailable_executor_evidence_stay_distinct() {
    let f = work_fixture();
    let goal = "release";
    let show = ["show", goal];
    f.dispatch("claude", &["--goal", goal], 0);
    f.agents("idle", "waiting_for_permission", "native-session");
    let blocked = &work(&f, &show, 0)["data"]["runs"][0];
    assert_eq!(blocked["observation"]["state"], "blocked");
    assert!(blocked["step"].is_null());

    fs::write(f.skills.join("query-fail"), "").unwrap();
    let unavailable = &work(&f, &show, 0)["data"]["runs"][0];
    assert_eq!(unavailable["observation"]["state"], "unknown");
    assert_eq!(unavailable["observation"]["cause"], "query_failed");
    assert!(unavailable["step"].is_null());
}

#[test]
fn incomplete_run_manifest_conceals_a_receipt_but_an_optional_step_does_not() {
    let f = work_fixture();
    let goal = "release";
    let show = ["show", goal];
    let dispatch = f.dispatch("codex", &["--goal", goal], 0);
    let id = dispatch["data"]["run_id"].as_str().unwrap();
    let run_dir = f.dir(id);
    let manifest = run_dir.join("run.json");
    let mut run = f.record(id);
    run["created_at"] = json!("2000-01-01T00:00:00Z");
    fs::write(&manifest, run.to_string()).unwrap();
    work(&f, &["update", id, "--attempt", "1", "--actor", "worker", "--step", "reviewing the candidate"], 0);
    f.status("exited", "COMPLETED");
    work(&f, &["assign", goal, "--task", "check the next candidate", "--owner", "coordinator"], 0);

    let before = &work(&f, &show, 0)["data"];
    let dispatch_next = json!({"kind":"dispatch","owner":"coordinator"});
    assert_eq!(before["incomplete"], false);
    assert_eq!(before["next_action"], dispatch_next);
    assert_eq!(before["runs"][0]["previous_step"]["text"], "reviewing the candidate");

    let step = run_dir.join("work-step.json");
    fs::write(&step, "{").unwrap();
    let optional_corrupt = &work(&f, &show, 0)["data"];
    assert_eq!(optional_corrupt["incomplete"], true);
    assert_eq!(optional_corrupt["next_action"], dispatch_next);
    assert_eq!(optional_corrupt["runs"][0]["observation"]["state"], "finished");
    assert!(optional_corrupt["runs"][0]["previous_step"].is_null());
    fs::remove_file(step).unwrap();

    for contents in [Some("{"), None] {
        match contents {
            Some(contents) => fs::write(&manifest, contents).unwrap(),
            None => fs::remove_file(&manifest).unwrap(),
        }
        let receipt_unknown = &work(&f, &show, 0)["data"];
        assert_eq!(receipt_unknown["incomplete"], true);
        assert_eq!(receipt_unknown["runs"], json!([]));
        assert_eq!(receipt_unknown["next_action"], json!({"kind":"inspect","owner":null}));
    }
}

#[test]
fn work_snapshot_shares_reads_and_excludes_writes() {
    let f = work_fixture();
    let goal = "release";
    let dispatch = f.dispatch("codex", &["--goal", goal], 0);
    let id = dispatch["data"]["run_id"].as_str().unwrap();
    let dir = f.dir(id);
    let mut run = f.record(id);
    run["created_at"] = json!("2000-01-01T00:00:00Z");
    fs::write(dir.join("run.json"), run.to_string()).unwrap();
    work(&f, &["assign", goal, "--task", "check the candidate", "--owner", "coordinator"], 0);

    let lock = fs::OpenOptions::new().read(true).write(true).open(dir.join("run.lock")).unwrap();
    lock.try_lock().unwrap();
    let uninspected = &work(&f, &["show", goal], 0)["data"];
    assert_eq!(uninspected["runs"][0]["id"], id);
    assert!(uninspected["runs"][0]["observation"].is_null());
    assert_eq!(uninspected["next_action"], json!({"kind":"inspect","owner":null}));
    lock.unlock().unwrap();

    lock.try_lock_shared().unwrap();
    let refreshed = &work(&f, &["show", goal], 0)["data"];
    assert_eq!(refreshed["runs"][0]["observation"]["state"], "running");
    assert_eq!(refreshed["next_action"], uninspected["next_action"]);

    let update = ["update", id, "--attempt", "1", "--actor", "worker", "--step", "reviewing the candidate"];
    let rejected = work(&f, &update, 1);
    assert!(rejected["error"].as_str().unwrap().contains("waiting for run.lock"), "{rejected}");
    assert!(!dir.join("work-step.json").exists());
    lock.unlock().unwrap();
    work(&f, &update, 0);
}

#[test]
fn compact_work_history_keeps_the_old_link_and_counts_omissions() {
    let f = work_fixture();
    let goal = "release";
    let dispatch = f.dispatch("codex", &["--goal", goal], 0);
    let linked = dispatch["data"]["run_id"].as_str().unwrap();
    work(&f, &["assign", goal, "--task", "check the candidate", "--owner", "coordinator"], 0);
    work(&f, &["link", goal, "--revision", "1", "--run", linked, "--attempt", "1"], 0);
    f.status("exited", "COMPLETED");

    let template = f.record(linked);
    let failed = json!({"state":"failed","target":{"executor":"codex"},"error":{"message":"launch failed","remediation":"retry"}});
    for index in 1..=18 {
        let id = format!("{linked}-{index:02}");
        let mut run = template.clone();
        run["id"] = json!(id);
        run["name"] = json!(id);
        match index {
            1 => run["launch"] = json!({"state":"starting","target":{"executor":"codex"}}),
            2 => run["launch"]["intent"]["state"] = json!("stopped"),
            3 | 8 | 16 => run["launch"] = failed.clone(),
            17 => {
                run["launch"] = failed.clone();
                run["goal"] = json!("unrelated goal");
            }
            18 => run["repo"] = json!(f.root.join("unrelated checkout")),
            _ => {}
        }
        fs::create_dir(f.dir(&id)).unwrap();
        fs::write(f.dir(&id).join("run.json"), run.to_string()).unwrap();
    }

    let shown = work(&f, &["show", goal], 0);
    let data = &shown["data"];
    let rows = data["runs"].as_array().unwrap();
    assert_eq!(rows.len(), 12, "{shown}");
    assert_eq!(rows[0]["id"], linked);
    assert_eq!(rows[0]["observation"]["state"], "finished");
    assert!(rows[1..].iter().all(|row| row["observation"].is_null()));
    assert_eq!(data["history"], json!({"terminal":3,"uninspected":2}));
    assert_eq!(data["incomplete"], false);
}

#[test]
fn compact_work_history_keeps_recent_native_observations_at_the_probe_limit() {
    let f = work_fixture();
    let goal = "release";
    let dispatch = f.dispatch("codex", &["--goal", goal], 0);
    let original = dispatch["data"]["run_id"].as_str().unwrap();
    let mut template = f.record(original);
    assert_eq!(template["launch"]["state"], "launched");
    template["created_at"] = json!("2000-01-01T00:00:00Z");
    fs::write(f.dir(original).join("run.json"), template.to_string()).unwrap();
    f.status("exited", "COMPLETED");

    for index in 1..=25 {
        let id = format!("{original}-{index:02}");
        let dir = f.dir(&id);
        let mut run = template.clone();
        run["id"] = json!(id);
        run["name"] = json!(id);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("run.json"), run.to_string()).unwrap();
        for file in ["run.pid", "thread-id", "run.lock"] {
            fs::copy(f.dir(original).join(file), dir.join(file)).unwrap();
        }
    }

    work(&f, &["assign", goal, "--task", "check the candidate", "--owner", "coordinator"], 0);
    let result = work(&f, &["show", goal], 0);
    let data = &result["data"];
    let rows = data["runs"].as_array().unwrap();
    assert_eq!(data["next_action"], json!({"kind":"inspect","owner":null}));
    assert_eq!(rows.len(), 12, "{result}");
    for (row, index) in rows.iter().zip((14..=25).rev()) {
        assert_eq!(row["id"], format!("{original}-{index:02}"));
        assert_eq!(row["observation"]["state"], "finished", "{row}");
    }
    assert_eq!(data["history"], json!({"terminal":0,"uninspected":14}));
    assert_eq!(data["incomplete"], false);

    for index in 13..25 {
        fs::remove_file(f.dir(&format!("{original}-{index:02}")).join("run.lock")).unwrap();
    }
    let newest = f.dir(&format!("{original}-25"));
    let lock = fs::OpenOptions::new().write(true).open(newest.join("run.lock")).unwrap();
    lock.try_lock().unwrap();
    let result = work(&f, &["show", goal], 0);
    let data = &result["data"];
    let rows = data["runs"].as_array().unwrap();
    assert_eq!(data["next_action"], json!({"kind":"inspect","owner":null}));
    assert_eq!(rows.len(), 12, "{result}");
    for (row, index) in rows.iter().zip((1..=12).rev()) {
        assert_eq!(row["id"], format!("{original}-{index:02}"));
        assert_eq!(row["observation"]["state"], "finished", "{row}");
    }
    assert_eq!(data["history"], json!({"terminal":0,"uninspected":14}));
}

#[test]
fn work_show_link_and_update_find_worktree_runs_via_source_repo() {
    let mut f = work_fixture();
    let goal = "wt-work";
    work(&f, &["assign", goal, "--task", "implement in worktree", "--owner", "coordinator"], 0);
    let dispatched = f.dispatch("codex", &["--goal", goal, "--worktree"], 0);
    let id = dispatched["data"]["run_id"].as_str().unwrap();
    let rec = f.record(id);
    assert_eq!(rec["source_repo"], json!(f.repo));
    assert_ne!(rec["repo"], json!(f.repo));

    let shown = &work(&f, &["show", goal], 0)["data"];
    assert_eq!(shown["runs"].as_array().unwrap().len(), 1, "{shown}");
    assert_eq!(shown["runs"][0]["id"], id);
    assert_eq!(shown["runs"][0]["observation"]["state"], "running");

    work(&f, &["link", goal, "--revision", "1", "--run", id, "--attempt", "1"], 0);
    work(&f, &["update", id, "--attempt", "1", "--actor", "worker", "--step", "editing in worktree"], 0);

    let linked = &work(&f, &["show", goal], 0)["data"];
    assert_eq!(linked["assignment"]["link"]["run_id"], id);
    assert_eq!(linked["assignment"]["link_status"], "current");
    assert_eq!(linked["runs"][0]["step"]["text"], "editing in worktree");
    assert_eq!(linked["next_action"], json!({"kind":"none","owner":null}));

    // An unrelated checkout still cannot see, link, or update the worktree run.
    f.repo = f.root.join("other-checkout");
    fs::create_dir(&f.repo).unwrap();
    f.git(&["init", "-q"]);
    f.git(&["commit", "--allow-empty", "-qm", "baseline"]);
    assert_eq!(work(&f, &["show", goal], 0)["data"]["runs"], json!([]));
    work(&f, &["assign", goal, "--task", "other", "--owner", "coordinator"], 0);
    assert_eq!(
        work(&f, &["link", goal, "--revision", "1", "--run", id, "--attempt", "1"], 1)["data"]["outcome"],
        "not_found"
    );
    assert_eq!(
        work(&f, &["update", id, "--attempt", "1", "--actor", "worker", "--step", "nope"], 1)["data"]["outcome"],
        "not_found"
    );
}
