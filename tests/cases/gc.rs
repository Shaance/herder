use super::*;
use std::time::{Duration, SystemTime};

fn vibe_export() -> String {
    json!({
        "outcome": "finished",
        "usage": {"input_tokens": 10, "output_tokens": 5, "cached_input_tokens": 2},
        "config": {"active_model": "alpha-model", "models": {"alpha-model": {"name": "alpha-model"}}},
    })
    .to_string()
}

fn gc(f: &Fixture, args: &[&str], expected: i32) -> Value {
    let mut command = vec!["gc"];
    command.extend_from_slice(args);
    f.call(&command, expected)["data"].clone()
}

/// Rewrite `run.json` in place, so a test can pin `created_at` or worktree fields.
fn edit_record(f: &Fixture, id: &str, edit: impl FnOnce(&mut Value)) {
    let path = f.dir(id).join("run.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    edit(&mut record);
    fs::write(&path, record.to_string()).unwrap();
}

/// A settled Vibe run carrying every artifact compaction and pruning look at.
fn finished_run(f: &Fixture, args: &[&str]) -> String {
    let id = f.dispatch("vibe", args, 0)["data"]["run_id"].as_str().unwrap().to_owned();
    let dir = f.dir(&id);
    fs::create_dir_all(dir.join("out/session/generations")).unwrap();
    fs::write(dir.join("out/export.json"), vibe_export()).unwrap();
    fs::write(dir.join("out/session/generations/checkpoint.json"), "{}").unwrap();
    fs::write(dir.join("input.md"), "implement this task\n").unwrap();
    fs::write(dir.join("brief.md"), "implement this task\n").unwrap();
    fs::write(dir.join("stderr.log"), "worker diagnostics\n").unwrap();
    fs::write(dir.join("launch.log"), "launched\n").unwrap();
    fs::write(dir.join("final.md"), "done\n").unwrap();
    fs::write(dir.join("events.jsonl"), "{\"type\":\"message\"}\n").unwrap();
    f.status("exited", "COMPLETED");
    let status = f.call(&["status", &id], 0);
    assert_eq!(status["data"]["observation"]["state"], "finished", "{status}");
    id
}

/// Artifacts a compact run must keep, so status, resume and usage keep working.
const KEPT_FILES: &[&str] =
    &["run.json", "final.md", "out/export.json", "input.md", "launch.log", "events.jsonl", "run.pid"];

#[test]
fn gc_dry_run_reports_exact_counts_without_deleting_anything() {
    let f = Fixture::new();
    let id = finished_run(&f, &[]);
    let dir = f.dir(&id);
    fs::remove_file(dir.join("run.lock")).unwrap();
    let before = gc(&f, &["--older-than", "0s", "--keep", "0", "--dry-run"], 0);
    assert_eq!(before["dry_run"], true);
    assert_eq!(before["runs_compacted"], 1, "{before}");
    assert!(before["bytes_reclaimed"].as_u64().unwrap() > 0, "{before}");
    for present in ["out/session", "stderr.log", "brief.md"] {
        assert!(dir.join(present).exists(), "a dry run must not delete {present}");
    }
    assert!(!dir.join("run.lock").exists(), "a dry run creates no lock file");

    let after = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert_eq!(before["runs_compacted"], after["runs_compacted"], "{after}");
    assert_eq!(before["sessions_pruned"], after["sessions_pruned"], "{after}");
    assert_eq!(before["bytes_reclaimed"], after["bytes_reclaimed"], "{after}");
    assert!(!dir.join("out/session").exists());
}

#[test]
fn gc_compact_removes_only_session_checkpoints_stderr_and_duplicate_brief() {
    let f = Fixture::new();
    let id = finished_run(&f, &[]);
    let dir = f.dir(&id);
    let report = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert_eq!(report["runs_compacted"], 1, "{report}");
    assert_eq!(report["runs_pruned"], 0, "{report}");
    for gone in ["out/session", "stderr.log", "brief.md"] {
        assert!(!dir.join(gone).exists(), "compaction must remove {gone}");
    }
    for path in KEPT_FILES {
        assert!(dir.join(path).exists(), "compaction must keep {path}");
    }
}

#[test]
fn gc_compact_keeps_brief_without_input_and_sessions_without_export() {
    let f = Fixture::new();
    let brief_only = finished_run(&f, &[]);
    fs::remove_file(f.dir(&brief_only).join("input.md")).unwrap();
    // Only the checkpoint still records this attempt's usage: it is the last evidence.
    let checkpoint_only = finished_run(&f, &[]);
    fs::remove_file(f.dir(&checkpoint_only).join("out/export.json")).unwrap();
    fs::create_dir_all(f.dir(&checkpoint_only).join("out/session/generations/g1")).unwrap();
    fs::write(f.dir(&checkpoint_only).join("out/session/CURRENT"), json!({"generation": "g1"}).to_string()).unwrap();
    fs::write(
        f.dir(&checkpoint_only).join("out/session/generations/g1/checkpoint.json"),
        json!({"committed_token_usage": {"input_tokens": 10, "output_tokens": 5}}).to_string(),
    )
    .unwrap();
    edit_record(&f, &checkpoint_only, |record| record["attempt_usage"] = json!([]));

    let report = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert_eq!(report["runs_compacted"], 2, "{report}");
    assert!(f.dir(&brief_only).join("brief.md").exists(), "a brief without input.md is the only copy");
    assert!(!f.dir(&brief_only).join("stderr.log").exists(), "the settled run still compacts");
    assert!(f.dir(&checkpoint_only).join("out/session").is_dir(), "usage read from the checkpoint keeps it");
}

#[test]
fn gc_prune_runs_deletes_only_eligible_directories_and_their_receipts() {
    let f = Fixture::new();
    let old = finished_run(&f, &["--request-id", "old-request"]);
    let kept = finished_run(&f, &["--request-id", "kept-request"]);
    edit_record(&f, &old, |record| record["created_at"] = json!("2026-01-01T00:00:00Z"));
    let receipt_for = |name: &str| {
        fs::read_dir(f.state.join("requests"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|extension| extension == "json"))
            .filter(|path| fs::read_to_string(path).unwrap().contains(name))
            .collect::<Vec<_>>()
    };
    assert_eq!(receipt_for(&old).len(), 1, "the old run has a receipt before pruning");
    assert_eq!(receipt_for(&kept).len(), 1);

    let report = gc(&f, &["--older-than", "0s", "--keep", "1", "--prune-runs"], 0);
    assert_eq!(report["runs_pruned"], 1, "{report}");
    assert_eq!(report["requests_pruned"], 1, "{report}");
    assert!(!f.dir(&old).exists(), "the eligible run directory is gone");
    assert!(f.dir(&kept).exists(), "the kept run survives");
    assert!(receipt_for(&old).is_empty(), "its dispatch receipt is gone");
    assert_eq!(receipt_for(&kept).len(), 1, "the kept run keeps its receipt");
}

#[test]
fn gc_duration_accepts_supported_units_and_rejects_junk_with_exit_two() {
    let f = Fixture::new();
    for value in ["0s", "30m", "24h", "7d", "2w"] {
        gc(&f, &["--older-than", value, "--dry-run"], 0);
    }
    for value in ["", "7", "d", "-1d", "7x", "1.5d", "7dd"] {
        let out = f.cmd().args(["--json", "gc", "--older-than", value]).output().unwrap();
        assert_eq!(out.status.code(), Some(2), "{value:?}: {}", String::from_utf8_lossy(&out.stdout));
    }
}

#[test]
fn gc_combines_older_than_and_keep_with_and() {
    let f = Fixture::new();
    let ids: Vec<_> = (0..4)
        .map(|index| {
            let id = finished_run(&f, &[]);
            edit_record(&f, &id, |record| {
                record["created_at"] = json!(format!("2026-01-0{}T00:00:00Z", index + 1));
            });
            id
        })
        .collect();
    // The newest two are all inside --keep; the two others are old enough.
    let report = gc(&f, &["--older-than", "0s", "--keep", "2", "--prune-runs"], 0);
    assert_eq!(report["runs_pruned"], 2, "{report}");
    assert!(f.dir(&ids[2]).exists() && f.dir(&ids[3]).exists(), "the newest two survive");
    assert!(!f.dir(&ids[0]).exists() && !f.dir(&ids[1]).exists(), "the oldest two are pruned");

    // Age alone is not enough: a run inside --keep stays, however old.
    let report = gc(&f, &["--older-than", "0s", "--keep", "10", "--prune-runs"], 0);
    assert_eq!(report["runs_pruned"], 0, "{report}");
    // The keep floor alone is not enough either: a recent run is never eligible.
    let recent = finished_run(&f, &[]);
    let report = gc(&f, &["--older-than", "30d", "--keep", "0", "--prune-runs"], 0);
    assert_eq!(report["runs_pruned"], 2, "the dated runs are older than 30d: {report}");
    assert!(f.dir(&recent).exists(), "a run younger than --older-than is never eligible");
}

#[test]
fn gc_never_prunes_a_run_whose_lock_is_held_even_with_force() {
    let f = Fixture::new();
    let id = finished_run(&f, &[]);
    let dir = f.dir(&id);
    let lock = fs::File::open(dir.join("run.lock")).unwrap();
    lock.try_lock().unwrap();
    for args in [
        &["--older-than", "0s", "--keep", "0"][..],
        &["--older-than", "0s", "--keep", "0", "--prune-runs"][..],
        &["--older-than", "0s", "--keep", "0", "--prune-runs", "--force"][..],
    ] {
        let report = gc(&f, args, 0);
        assert_eq!(report["skipped_live"], 1, "{args:?}: {report}");
        assert_eq!(report["runs_pruned"], 0, "{args:?}: {report}");
        assert_eq!(report["runs_compacted"], 0, "{args:?}: {report}");
        assert!(dir.join("run.json").exists(), "{args:?} must not touch a locked run");
    }
    drop(lock);
    assert_eq!(gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs"], 0)["runs_pruned"], 1);
}

#[test]
fn gc_never_prunes_a_running_worker() {
    let f = Fixture::new();
    let running = f.launch("vibe");
    f.status("alive", "RUNNING");
    for args in [
        &["--older-than", "0s", "--keep", "0", "--prune-runs"][..],
        &["--older-than", "0s", "--keep", "0", "--prune-runs", "--force"][..],
        &["--older-than", "0s", "--keep", "0", "--force"][..],
    ] {
        let report = gc(&f, args, 0);
        assert_eq!(report["skipped_live"], 1, "{args:?}: {report}");
        assert_eq!(report["runs_pruned"], 0, "{args:?}: {report}");
        assert!(f.dir(&running).exists(), "{args:?} must not prune a live worker");
    }
}

#[test]
fn gc_skips_unknown_observations_until_forced() {
    let f = Fixture::new();
    let unconfirmed = f.launch("vibe");
    fs::write(f.skills.join("query-fail"), "").unwrap();
    let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs"], 0);
    assert_eq!(report["skipped_live"], 1, "{report}");
    assert_eq!(report["runs_pruned"], 0, "{report}");
    assert!(f.dir(&unconfirmed).exists());

    let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs", "--force"], 0);
    assert_eq!(report["runs_pruned"], 1, "{report}");
    assert!(!f.dir(&unconfirmed).exists(), "an unconfirmed observation is force-prunable");
}

#[test]
fn gc_skips_active_worktrees_and_pending_claude_trust_unless_forced() {
    let f = Fixture::new();
    let id = finished_run(&f, &[]);
    let dir = f.dir(&id);
    let managed = |trust: Value| {
        edit_record(&f, &id, |record| {
            record["source_repo"] = json!(f.repo);
            record["worktree_managed"] = json!(true);
            match trust {
                Value::Null => {
                    record.as_object_mut().unwrap().remove("claude_trust_file");
                }
                _ => record["claude_trust_file"] = trust,
            }
        });
    };
    managed(json!(f.root.join("claude-trust.json")));
    let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs"], 0);
    assert_eq!(report["skipped_worktree"], 1, "{report}");
    assert!(dir.join("run.json").exists(), "a pending trust revocation must survive");

    managed(Value::Null);
    let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs"], 0);
    assert_eq!(report["skipped_worktree"], 1, "an active managed worktree is skipped: {report}");
    assert!(dir.join("run.json").exists());

    let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs", "--force"], 0);
    assert_eq!(report["runs_pruned"], 1, "{report}");
    assert!(!dir.exists());
}

#[test]
fn gc_skips_runs_referenced_by_a_writer_slot_or_goal_link() {
    for reference in ["writer", "work"] {
        let f = Fixture::new();
        let id = finished_run(&f, &["--goal", "release"]);
        match reference {
            "writer" => {
                fs::create_dir_all(f.state.join("writers")).unwrap();
                fs::write(f.state.join("writers/abc.owner"), &id).unwrap();
            }
            _ => {
                f.call(&["work", "assign", "release", "--task", "ship", "--owner", "lead", "--repo", "."], 0);
                let link =
                    ["work", "link", "release", "--revision", "1", "--run", &id, "--attempt", "1", "--repo", "."];
                f.call(&link, 0);
            }
        }
        let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs"], 0);
        assert_eq!(report["skipped_referenced"], 1, "{reference}: {report}");
        assert!(f.dir(&id).join("run.json").exists(), "{reference} must survive");
        let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs", "--force"], 0);
        assert_eq!(report["runs_pruned"], 1, "{reference}: {report}");
    }
}

/// Create `vibe-sessions/unified/<name>` with an old mtime and, optionally, a held lock.
fn session_store(f: &Fixture, name: &str, age: Duration, held: bool) -> PathBuf {
    let path = f.state.join("vibe-sessions/unified").join(name);
    fs::create_dir_all(path.join("tool-results")).unwrap();
    fs::write(path.join("meta.json"), "{}\n").unwrap();
    let old = SystemTime::now() - age;
    fs::File::open(&path).unwrap().set_modified(old).unwrap();
    if held {
        let active = f.state.join("vibe-sessions/active");
        fs::create_dir_all(&active).unwrap();
        let lock = fs::File::create(active.join(format!("{name}.lock"))).unwrap();
        lock.try_lock().unwrap();
        std::mem::forget(lock);
    }
    path
}

fn own_session(f: &Fixture, id: &str, session: &str) {
    let dir = f.dir(id);
    fs::write(dir.join("session-id"), format!("{session}\n")).unwrap();
    fs::write(dir.join("vibe-session-save-dir"), f.state.join("vibe-sessions").to_str().unwrap()).unwrap();
    edit_record(f, id, |record| record["launch"]["native"]["session_id"] = json!(session));
}

#[test]
fn gc_prunes_an_owned_session_store_and_leaves_unified_invariants_intact() {
    let f = Fixture::new();
    let id = finished_run(&f, &[]);
    let session = "11111111-2222-3333-4444-555555555555";
    own_session(&f, &id, session);
    let store = session_store(&f, session, Duration::from_secs(3600), false);
    let meta_lock = f.state.join("vibe-sessions/unified/.vibe-meta-00.lock");
    fs::write(&meta_lock, "").unwrap();
    let regular = f.state.join("vibe-sessions/unified/loose-file");
    fs::write(&regular, "keep me").unwrap();
    let target = f.root.join("outside-target");
    fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, f.state.join("vibe-sessions/unified/aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee"))
        .unwrap();

    let report = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert_eq!(report["runs_compacted"], 1, "{report}");
    assert_eq!(report["sessions_pruned"], 1, "{report}");
    assert!(!store.exists(), "the session store is pruned with its run");
    assert!(meta_lock.exists(), "a dotfile lock is never deleted");
    assert!(regular.exists(), "a regular file inside unified/ is not a session store");
    assert!(target.exists(), "a symlinked session store is never followed or deleted");
}

#[test]
fn gc_sweeps_old_orphan_sessions_but_not_locked_or_recent_ones() {
    let f = Fixture::new();
    let orphan = session_store(&f, "99999999-8888-7777-6666-555555555555", Duration::from_secs(3600), false);
    let locked = session_store(&f, "22222222-2222-2222-2222-222222222222", Duration::from_secs(3600), true);
    let recent = session_store(&f, "33333333-3333-3333-3333-333333333333", Duration::from_secs(30), false);
    let report = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert_eq!(report["sessions_pruned"], 1, "{report}");
    assert!(!orphan.exists(), "an old unreferenced session store is swept");
    assert!(locked.exists(), "a held active lock means a live session");
    assert!(recent.exists(), "a session inside the launch gate floor is kept");

    // --force waives the five-minute floor; a held lock is still never touched.
    let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--force"], 0);
    assert_eq!(report["sessions_pruned"], 1, "{report}");
    assert!(!recent.exists(), "the launch gate floor is waived by --force");
    assert!(locked.exists(), "a held active lock is never overridden");
}

#[test]
fn gc_keeps_a_session_store_a_retained_run_still_references() {
    let f = Fixture::new();
    let session = "44444444-4444-4444-4444-444444444444";
    let old = finished_run(&f, &[]);
    let kept = finished_run(&f, &[]);
    for id in [&old, &kept] {
        own_session(&f, id, session);
    }
    edit_record(&f, &old, |record| record["created_at"] = json!("2026-01-01T00:00:00Z"));
    let store = session_store(&f, session, Duration::from_secs(3600), false);
    let report = gc(&f, &["--older-than", "0s", "--keep", "1", "--prune-runs"], 0);
    assert_eq!(report["runs_pruned"], 1, "{report}");
    assert_eq!(report["sessions_pruned"], 0, "{report}");
    assert!(store.exists(), "the retained run still owns this session store");

    // Once the last owner is gone, the store is swept.
    assert_eq!(gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs"], 0)["runs_pruned"], 1);
    assert!(!store.exists(), "no run owns the store any more");
}
