use super::*;
use serde_json::json;
use std::os::unix::fs::PermissionsExt;

#[test]
fn a_job_record_reads_an_absent_null_or_true_self_wake() {
    let job = |self_wake: &str| {
        serde_json::from_str::<Job>(&format!(
            r#"{{"cwd":"/repo","sessionId":"s","state":"done","updatedAt":"2026-01-01T00:00:00Z","inFlight":{{"tasks":0,"queued":0,"kinds":[]}}{self_wake}}}"#
        ))
        .unwrap()
        .self_wake
    };
    assert!(!job(""));
    assert!(!job(r#","selfWake":null"#));
    assert!(job(r#","selfWake":true"#));
}

#[test]
fn sweep_uses_current_pressure_and_only_releases_owned_quiet_workers() {
    const FIXTURE: &str = "HERDER_PRESSURE_TEST_DIR";
    let now = SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000);
    if let Some(root) = std::env::var_os(FIXTURE).map(PathBuf::from) {
        let store = Store::at(root.clone()).unwrap();
        assert_eq!(sweep(&store, now, || Ok(false)).unwrap(), 0);
        assert!(!root.join("queried").exists());
        let mut samples = 0;
        let released = sweep(&store, now, || {
            samples += 1;
            Ok(samples <= 3)
        })
        .unwrap();
        assert_eq!(samples, 4, "initial gate and recheck for each otherwise eligible worker");
        assert_eq!(released, 2);
        assert_eq!(fs::read_to_string(root.join("stopped")).unwrap(), "aaaa00\naaaa11\n");
        fs::write(root.join("fail-listing"), "").unwrap();
        let error = sweep(&store, now, || Ok(true)).unwrap_err().to_string();
        assert!(error.contains("Released 0 Claude workers") && error.contains("run 00-deleted-repo"), "{error}");
        assert!(error.contains("listing failed"), "{error}");
        return;
    }

    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let repo = root.join("repo");
    let profile = root.join("profile");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(profile.join("sessions")).unwrap();
    let mut listing = vec![];
    let scenarios = [
        ("00-deleted-repo", "aaaa00", "deleted"),
        ("01-eligible", "aaaa11", "done"),
        ("02-working", "aaaa22", "working"),
        ("03-recent", "aaaa33", "recent"),
        ("04-queued", "aaaa44", "queued"),
        ("04-running-child", "aaaa4a", "child"),
        ("05-cron", "aaaa55", "scheduled"),
        ("06-reopened", "aaaa66", "reopened"),
        ("06-wrong-checkout", "aaaa6a", "wrong-checkout"),
        ("07-locked", "aaaa77", "locked"),
        ("08-eligible-after-recovery", "aaaa88", "done"),
        ("unowned", "aaaa99", "unowned"),
    ];
    let past = |seconds| now - Duration::from_secs(seconds);
    for (index, (run_id, job_id, scenario)) in scenarios.iter().enumerate() {
        let cwd = if *scenario == "deleted" { &root.join("deleted") } else { &repo };
        let pid = 4300 + index;
        let session = format!("session-{job_id}");
        let run_dir = root.join("runs").join(run_id);
        if *scenario != "unowned" {
            fs::create_dir_all(&run_dir).unwrap();
            fs::write(
                run_dir.join("run.json"),
                json!({
                    "id": run_id, "name": run_id, "brief": run_dir.join("input.md"),
                    "repo": cwd, "verifications": [], "authorized_paths": [],
                    "attempt": 1, "created_at": store::timestamp_at(past(8000)),
                    "launch": {"state": "launched", "intent": {"state": "running"},
                        "native": {"executor": "claude", "id": job_id, "session_id": session, "profile": profile}}
                })
                .to_string(),
            )
            .unwrap();
            store::load(&run_dir).unwrap();
            let report = fs::File::create(run_dir.join("final.md")).unwrap();
            use std::io::Write;
            (&report).write_all(b"saved report").unwrap();
            report.set_times(fs::FileTimes::new().set_modified(past(7100))).unwrap();
        }
        let job_dir = profile.join("jobs").join(job_id);
        fs::create_dir_all(&job_dir).unwrap();
        let state = if *scenario == "working" { "working" } else { "done" };
        let queued = u32::from(*scenario == "queued");
        let tasks = u32::from(*scenario == "child");
        let kinds = if *scenario == "scheduled" { vec!["session_cron"] } else { vec![] };
        fs::write(
            job_dir.join("state.json"),
            json!({
                "state": state, "sessionId": session, "cwd": cwd, "updatedAt": store::timestamp_at(past(7000)),
                "children": [{"id": "pr", "href": "https://example.invalid/pull/1", "kind": "pr"}],
                "inFlight": {"tasks": tasks, "queued": queued, "kinds": kinds, "drainableMonitors": 0}
            })
            .to_string(),
        )
        .unwrap();
        let started = if *scenario == "reopened" { past(6800) } else { past(8000) };
        let idle = if *scenario == "recent" { past(1800) } else { past(6500) };
        fs::write(
            profile.join("sessions").join(format!("{pid}.json")),
            json!({
                "pid": pid, "jobId": job_id, "sessionId": session, "cwd": cwd, "status": "idle",
                "startedAt": epoch_ms(started).unwrap(), "statusUpdatedAt": epoch_ms(idle).unwrap()
            })
            .to_string(),
        )
        .unwrap();
        let listed_cwd = if *scenario == "wrong-checkout" { &root.join("changed") } else { cwd };
        listing.push(json!({
            "id": job_id, "kind": "background", "sessionId": session,
            "cwd": listed_cwd, "status": "idle", "state": state, "pid": pid
        }));
    }
    fs::write(root.join("listing"), serde_json::to_vec(&listing).unwrap()).unwrap();
    let lock = fs::File::create(root.join("runs/07-locked/claude-worker.lock")).unwrap();
    lock.lock().unwrap();
    let claude = root.join("claude");
    fs::write(
        &claude,
        r#"#!/bin/sh
set -eu
test "$(pwd -P)" = /
case "$1" in
agents)
touch "$HERDER_PRESSURE_TEST_DIR/queried"
    if test -f "$HERDER_PRESSURE_TEST_DIR/fail-listing"; then echo 'listing failed' >&2; exit 75; fi
cat "$HERDER_PRESSURE_TEST_DIR/listing";;
stop) printf '%s\n' "$2" >> "$HERDER_PRESSURE_TEST_DIR/stopped";;
*) exit 1;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(claude, fs::Permissions::from_mode(0o700)).unwrap();
    let ps = root.join("ps");
    fs::write(&ps, "#!/bin/sh\nexit 1\n").unwrap();
    fs::set_permissions(ps, fs::Permissions::from_mode(0o700)).unwrap();
    // The child keeps the test executor on its own PATH and contends for the real worker lock.
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "claude::release::tests::sweep_uses_current_pressure_and_only_releases_owned_quiet_workers",
            "--nocapture",
        ])
        .env(FIXTURE, &root)
        .env("PATH", format!("{}:/bin:/usr/bin", root.display()))
        .output()
        .unwrap();
    let transcript = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && transcript.contains("1 passed"),
        "{transcript}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
