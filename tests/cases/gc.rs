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

/// gc observes runs passively, so the fixture's stub status scripts apply only when the
/// passive-status marker opts them in (as `work show` tests do).
fn gc_fixture() -> Fixture {
    let f = Fixture::new();
    fs::write(f.skills.join(".herder-passive-status-v1"), "").unwrap();
    f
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

/// Sum every regular file's bytes under `path`, so a byte total is checked against an explicit
/// oracle instead of against another run of the same code.
fn tree_bytes(path: &Path) -> u64 {
    let meta = fs::symlink_metadata(path).unwrap();
    if !meta.is_dir() {
        return meta.len();
    }
    fs::read_dir(path).unwrap().map(|entry| tree_bytes(&entry.unwrap().path())).sum()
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

/// Every artifact default compaction is expected to remove from `finished_run`'s directory.
const COMPACTED_PATHS: &[&str] = &["out/session", "stderr.log", "brief.md"];

#[test]
fn gc_dry_run_matches_the_real_pass_on_an_unobserved_run() {
    let f = gc_fixture();
    let id = finished_run(&f, &[]);
    let dir = f.dir(&id);
    // Drop the recorded usage: the settled run still owes extraction its evidence, so the
    // preview must compute eligibility from the artifacts exactly as a real pass does.
    edit_record(&f, &id, |record| {
        record.as_object_mut().unwrap().remove("attempt_usage");
    });
    let expected = COMPACTED_PATHS.iter().map(|name| tree_bytes(&dir.join(name))).sum::<u64>();
    assert!(expected > 0);
    assert!(f.record(&id).get("attempt_usage").is_none());
    fs::remove_file(dir.join("run.lock")).unwrap();

    let before = gc(&f, &["--older-than", "0s", "--keep", "0", "--dry-run"], 0);
    assert_eq!(before["dry_run"], true);
    assert_eq!(before["runs_compacted"], 1, "{before}");
    assert_eq!(before["bytes_reclaimed"].as_u64(), Some(expected), "{before}");
    for present in COMPACTED_PATHS {
        assert!(dir.join(present).exists(), "a dry run must not delete {present}");
    }
    assert!(!dir.join("run.lock").exists(), "a dry run creates no lock file");
    assert!(f.record(&id).get("attempt_usage").is_none(), "a dry run writes no usage");

    let after = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert_eq!(after["runs_compacted"], 1, "{after}");
    assert_eq!(after["bytes_reclaimed"].as_u64(), Some(expected), "{after}");
    for gone in COMPACTED_PATHS {
        assert!(!dir.join(gone).exists(), "compaction must remove {gone}");
    }
}

#[test]
fn gc_compact_removes_only_session_checkpoints_stderr_and_duplicate_brief() {
    let f = gc_fixture();
    let id = finished_run(&f, &[]);
    let dir = f.dir(&id);
    let report = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert_eq!(report["runs_compacted"], 1, "{report}");
    assert_eq!(report["runs_pruned"], 0, "{report}");
    for gone in COMPACTED_PATHS {
        assert!(!dir.join(gone).exists(), "compaction must remove {gone}");
    }
    for path in KEPT_FILES {
        assert!(dir.join(path).exists(), "compaction must keep {path}");
    }
}

/// A failed run keeps its stderr log: rate-limit and DIED diagnostics are read from it.
#[test]
fn gc_compact_keeps_stderr_on_failed_and_stopped_runs() {
    for verdict in ["FAILED", "STOPPED"] {
        let f = gc_fixture();
        let id = f.launch("vibe");
        let dir = f.dir(&id);
        fs::create_dir_all(dir.join("out/session")).unwrap();
        fs::write(dir.join("out/export.json"), vibe_export()).unwrap();
        fs::write(dir.join("stderr.log"), "worker diagnostics\n").unwrap();
        f.status("exited", verdict);
        let state = f.call(&["status", &id], 0)["data"]["observation"]["state"].as_str().unwrap().to_owned();
        assert!(matches!(state.as_str(), "failed" | "stopped"), "{state}");

        let report = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
        assert_eq!(report["runs_compacted"], 1, "{verdict}: {report}");
        assert!(dir.join("stderr.log").exists(), "{verdict}: stderr diagnostics must survive compaction");
        assert!(!dir.join("out/session").exists(), "{verdict}: the settled checkpoint still compacts");
    }
}

/// Only a byte-identical script copy of the brief is redundant; an edited brief.md stays.
#[test]
fn gc_compact_keeps_a_brief_whose_bytes_differ_from_input() {
    let f = gc_fixture();
    let id = finished_run(&f, &[]);
    let dir = f.dir(&id);
    fs::write(dir.join("brief.md"), "an edited brief\n").unwrap();
    let report = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert_eq!(report["runs_compacted"], 1, "{report}");
    assert!(dir.join("brief.md").exists(), "a brief that differs from input.md is not redundant");
    assert!(dir.join("input.md").exists(), "input.md is always kept");
    assert!(!dir.join("stderr.log").exists(), "the rest of the pass still compacts");
}

/// A symlinked `out*` or `vibe-sessions/unified` parent is never followed or descended into.
#[test]
fn gc_never_descends_into_a_symlinked_out_or_unified_directory() {
    let f = gc_fixture();
    let id = finished_run(&f, &[]);
    let dir = f.dir(&id);
    let outside = f.root.join("outside-out");
    fs::create_dir_all(outside.join("session")).unwrap();
    fs::write(outside.join("session/checkpoint.json"), "{}").unwrap();
    fs::write(outside.join("export.json"), vibe_export()).unwrap();
    fs::remove_dir_all(dir.join("out")).unwrap();
    std::os::unix::fs::symlink(&outside, dir.join("out")).unwrap();

    let target = f.root.join("outside-unified");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join("kept"), "not a session store").unwrap();
    let session = "77777777-6666-5555-4444-333333333333";
    fs::create_dir_all(target.join(session)).unwrap();
    fs::File::open(target.join(session)).unwrap().set_modified(SystemTime::now() - Duration::from_secs(3600)).unwrap();
    fs::create_dir_all(f.state.join("vibe-sessions")).unwrap();
    std::os::unix::fs::symlink(&target, f.state.join("vibe-sessions/unified")).unwrap();

    let report = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert_eq!(report["runs_compacted"], 1, "{report}");
    assert_eq!(report["sessions_pruned"], 0, "{report}");
    assert!(!dir.join("stderr.log").exists(), "the rest of the pass still compacts");
    assert!(outside.join("session/checkpoint.json").exists(), "a symlinked out* is never entered");
    assert!(target.join("kept").exists(), "a symlinked unified parent is never entered");
    assert!(target.join(session).is_dir(), "a store behind a symlinked parent is never swept");

    // With a real unified directory again, the same store is swept: the symlink was the only reason.
    fs::remove_file(f.state.join("vibe-sessions/unified")).unwrap();
    fs::rename(target.join(session), f.state.join("vibe-sessions/unified-placeholder")).unwrap();
    fs::create_dir_all(f.state.join("vibe-sessions/unified")).unwrap();
    fs::rename(f.state.join("vibe-sessions/unified-placeholder"), f.state.join("vibe-sessions/unified").join(session))
        .unwrap();
    let report = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert_eq!(report["sessions_pruned"], 1, "{report}");
    assert!(!f.state.join("vibe-sessions/unified").join(session).exists());
}

#[test]
fn gc_compact_keeps_brief_without_input_and_sessions_without_usage() {
    let f = gc_fixture();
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

/// A zero-byte `export.json` is not export evidence: the checkpoint stays the only record.
#[test]
fn gc_compact_keeps_a_checkpoint_whose_export_is_empty() {
    let f = gc_fixture();
    let id = finished_run(&f, &[]);
    let dir = f.dir(&id);
    fs::write(dir.join("out/export.json"), "").unwrap();
    fs::create_dir_all(dir.join("out/session/generations/g1")).unwrap();
    fs::write(dir.join("out/session/CURRENT"), json!({"generation": "g1"}).to_string()).unwrap();
    fs::write(
        dir.join("out/session/generations/g1/checkpoint.json"),
        json!({"committed_token_usage": {"input_tokens": 10, "output_tokens": 5}}).to_string(),
    )
    .unwrap();
    edit_record(&f, &id, |record| record["attempt_usage"] = json!([]));
    assert_eq!(f.call(&["status", &id], 0)["data"]["run"]["attempt_usage"][0]["source"], "vibe_checkpoint");

    gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert!(dir.join("out/session").is_dir(), "an empty export must not delete the only checkpoint");
    let status = f.call(&["status", &id], 0);
    assert_eq!(status["data"]["run"]["attempt_usage"][0]["source"], "vibe_checkpoint", "{status}");
    assert_eq!(status["data"]["run"]["attempt_usage"][0]["input_tokens"], json!(10), "{status}");
}

/// Compaction keeps a retained run's `vibe-sessions/unified/<sid>` store; only `--prune-runs`
/// (or the sweep after the last owner is gone) reclaims it.
#[test]
fn gc_compact_keeps_the_session_store_of_a_retained_run() {
    let f = gc_fixture();
    let id = finished_run(&f, &[]);
    let session = "11111111-2222-3333-4444-555555555555";
    own_session(&f, &id, session);
    let store = session_store(&f, session, Duration::from_secs(3600), false);

    // A compaction never deletes a retained run's store, whatever the age floor says.
    let report = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert_eq!(report["runs_compacted"], 1, "{report}");
    assert_eq!(report["sessions_pruned"], 0, "{report}");
    assert!(store.is_dir(), "a retained run keeps its session store so resume keeps working");

    let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs"], 0);
    assert_eq!(report["runs_pruned"], 1, "{report}");
    assert_eq!(report["sessions_pruned"], 1, "{report}");
    assert!(!store.exists(), "the store is swept once no retained run owns it");
}

#[test]
fn gc_prune_runs_deletes_only_eligible_directories_and_their_receipts() {
    let f = gc_fixture();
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

/// A receipt whose run is still staging (`runs/.<id>.pending`) is not a vanished run's receipt.
#[test]
fn gc_prune_runs_keeps_the_receipt_of_a_still_staging_run() {
    let f = gc_fixture();
    let id = finished_run(&f, &["--request-id", "staging-request"]);
    fs::remove_dir_all(f.dir(&id)).unwrap();
    let pending = f.state.join("runs").join(format!(".{id}.pending"));
    fs::create_dir_all(&pending).unwrap();
    let receipt = fs::read_dir(f.state.join("requests"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|extension| extension == "json"))
        .unwrap();
    // Fresh mtime, so only the pending directory keeps this receipt.
    assert!(
        SystemTime::now().duration_since(fs::symlink_metadata(&receipt).unwrap().modified().unwrap()).unwrap()
            < Duration::from_secs(60)
    );

    let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs"], 0);
    assert_eq!(report["requests_pruned"], 0, "{report}");
    assert!(receipt.exists(), "a pending dispatch receipt must survive");
    assert!(pending.is_dir(), "the staging directory is not a run this pass prunes");
}

#[test]
fn gc_duration_accepts_supported_units_and_rejects_junk_with_exit_two() {
    let f = gc_fixture();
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
    let f = gc_fixture();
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
    let f = gc_fixture();
    let id = finished_run(&f, &[]);
    let dir = f.dir(&id);
    let lock = fs::File::open(dir.join("run.lock")).unwrap();
    lock.try_lock().unwrap();
    for args in [
        &["--older-than", "0s", "--keep", "0"][..],
        &["--older-than", "0s", "--keep", "0", "--prune-runs"][..],
        &["--older-than", "0s", "--keep", "0", "--prune-runs", "--force"][..],
        &["--older-than", "0s", "--keep", "0", "--dry-run"][..],
        &["--older-than", "0s", "--keep", "0", "--dry-run", "--force"][..],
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

/// A live worker observed through the fixture's configured status script is never reclaimed.
#[test]
fn gc_never_prunes_a_running_worker() {
    let f = gc_fixture();
    let running = f.launch("vibe");
    f.status("alive", "RUNNING");
    for args in [
        &["--older-than", "0s", "--keep", "0", "--prune-runs"][..],
        &["--older-than", "0s", "--keep", "0", "--prune-runs", "--force"][..],
        &["--older-than", "0s", "--keep", "0", "--force"][..],
        &["--older-than", "0s", "--keep", "0", "--dry-run"][..],
    ] {
        let report = gc(&f, args, 0);
        assert_eq!(report["skipped_live"], 1, "{args:?}: {report}");
        assert_eq!(report["runs_pruned"], 0, "{args:?}: {report}");
        assert!(f.dir(&running).exists(), "{args:?} must not prune a live worker");
    }
}

/// An unconfirmed launch (`State::Starting`) is never reclaimed, forced or not.
#[test]
fn gc_skips_an_unconfirmed_starting_run_even_under_force() {
    let f = gc_fixture();
    let id = f.launch("vibe");
    f.status("alive", "RUNNING");
    edit_record(&f, &id, |record| {
        record["launch"] = json!({"state": "starting", "target": {"executor": "vibe"}});
    });
    for args in [
        &["--older-than", "0s", "--keep", "0", "--prune-runs"][..],
        &["--older-than", "0s", "--keep", "0", "--prune-runs", "--force"][..],
        &["--older-than", "0s", "--keep", "0", "--force"][..],
        &["--older-than", "0s", "--keep", "0", "--dry-run"][..],
    ] {
        let report = gc(&f, args, 0);
        assert_eq!(report["skipped_live"], 1, "{args:?}: {report}");
        assert_eq!(report["runs_pruned"], 0, "{args:?}: {report}");
        assert_eq!(report["runs_compacted"], 0, "{args:?}: {report}");
        assert!(f.dir(&id).exists(), "{args:?} must not reclaim a starting run");
    }
}

#[test]
fn gc_skips_unknown_observations_even_under_force() {
    let f = gc_fixture();
    let unconfirmed = f.launch("vibe");
    fs::write(f.skills.join("query-fail"), "").unwrap();
    for args in [
        &["--older-than", "0s", "--keep", "0", "--prune-runs"][..],
        &["--older-than", "0s", "--keep", "0", "--prune-runs", "--force"][..],
        &["--older-than", "0s", "--keep", "0", "--dry-run", "--force"][..],
    ] {
        let report = gc(&f, args, 0);
        assert_eq!(report["skipped_live"], 1, "{args:?}: {report}");
        assert_eq!(report["runs_pruned"], 0, "{args:?}: {report}");
        assert!(f.dir(&unconfirmed).exists(), "{args:?}: an unconfirmed run is never reclaimed");
    }
}

#[test]
fn gc_skips_active_worktrees_and_pending_claude_trust_even_under_force() {
    let f = gc_fixture();
    let id = finished_run(&f, &[]);
    let dir = f.dir(&id);
    let managed = |trust: Value, active: bool| {
        edit_record(&f, &id, |record| {
            record["source_repo"] = json!(f.repo);
            record["worktree_managed"] = json!(active);
            match trust {
                Value::Null => {
                    record.as_object_mut().unwrap().remove("claude_trust_file");
                }
                _ => record["claude_trust_file"] = trust,
            }
        });
    };
    let forced = ["--older-than", "0s", "--keep", "0", "--prune-runs", "--force"];
    // A pending Claude trust entry is revoked by `herder clean`; never delete its run record.
    managed(json!(f.root.join("claude-trust.json")), false);
    let report = gc(&f, &forced, 0);
    assert_eq!(report["skipped_worktree"], 1, "{report}");
    assert_eq!(report["runs_pruned"], 0, "{report}");
    assert!(dir.join("run.json").exists(), "a pending trust revocation must survive --force");

    managed(Value::Null, true);
    let report = gc(&f, &forced, 0);
    assert_eq!(report["skipped_worktree"], 1, "an active managed worktree is skipped: {report}");
    assert_eq!(report["runs_pruned"], 0, "{report}");
    assert!(dir.join("run.json").exists(), "an active managed worktree must survive --force");

    managed(Value::Null, false);
    let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs"], 0);
    assert_eq!(report["runs_pruned"], 1, "a removed worktree with no pending trust is prunable: {report}");
    assert!(!dir.exists());
}

#[test]
fn gc_skips_runs_referenced_by_a_writer_slot_or_goal_link_even_under_force() {
    for reference in ["writer", "work"] {
        let f = gc_fixture();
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
        for args in [
            &["--older-than", "0s", "--keep", "0", "--prune-runs"][..],
            &["--older-than", "0s", "--keep", "0", "--prune-runs", "--force"][..],
        ] {
            let report = gc(&f, args, 0);
            assert_eq!(report["skipped_referenced"], 1, "{reference} {args:?}: {report}");
            assert_eq!(report["runs_pruned"], 0, "{reference} {args:?}: {report}");
            assert!(f.dir(&id).join("run.json").exists(), "{reference} {args:?} must survive");
        }
    }
}

/// An unreadable reference record fails the pass instead of silently dropping its reference.
#[test]
fn gc_fails_closed_on_an_unreadable_reference_record() {
    let f = gc_fixture();
    let id = finished_run(&f, &[]);
    fs::create_dir_all(f.state.join("writers")).unwrap();
    fs::write(f.state.join("writers/abc.owner"), &id).unwrap();
    fs::remove_file(f.state.join("writers/abc.owner")).unwrap();
    fs::create_dir(f.state.join("writers/abc.owner")).unwrap();
    let failed = f.call(&["gc", "--older-than", "0s", "--keep", "0", "--prune-runs"], 1);
    assert!(
        failed["error"].as_str().unwrap().contains("abc.owner"),
        "an unreadable writer owner must fail the pass: {failed}"
    );
    assert!(f.dir(&id).join("run.json").exists(), "no run is pruned when references cannot be read");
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
fn gc_prunes_an_orphan_session_store_and_leaves_unified_invariants_intact() {
    let f = gc_fixture();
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

    // Compact keeps the retained run's store; pruning the run sweeps it as an orphan.
    let report = gc(&f, &["--older-than", "0s", "--keep", "0"], 0);
    assert_eq!(report["runs_compacted"], 1, "{report}");
    assert_eq!(report["sessions_pruned"], 0, "{report}");
    assert!(store.is_dir(), "a retained run keeps its session store");
    let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs"], 0);
    assert_eq!(report["runs_pruned"], 1, "{report}");
    assert_eq!(report["sessions_pruned"], 1, "{report}");
    assert!(!store.exists(), "the orphaned session store is swept once its run is gone");
    assert!(meta_lock.exists(), "a dotfile lock is never deleted");
    assert!(regular.exists(), "a regular file inside unified/ is not a session store");
    assert!(target.exists(), "a symlinked session store is never followed or deleted");
}

#[test]
fn gc_sweeps_old_orphan_sessions_but_not_locked_or_recent_ones() {
    let f = gc_fixture();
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
    let f = gc_fixture();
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

/// A Vibe run whose `session-id` is not written yet still owns the session its event stream opens.
#[test]
fn gc_keeps_a_session_named_only_by_a_late_event_stream() {
    let f = gc_fixture();
    let session = "55555555-4444-3333-2222-111111111111";
    let retained = completed_vibe_run(&f);
    let dir = f.dir(&retained);
    fs::remove_file(dir.join("session-id")).unwrap();
    fs::write(dir.join("vibe-session-save-dir"), f.state.join("vibe-sessions").to_str().unwrap()).unwrap();
    edit_record(&f, &retained, |record| {
        record["launch"] = json!({"state": "starting", "target": {"executor": "vibe"}});
    });
    fs::write(dir.join("events.jsonl"), json!({"sessionId": session}).to_string() + "\n").unwrap();
    let store = session_store(&f, session, Duration::from_secs(3600), false);

    let report = gc(&f, &["--older-than", "0s", "--keep", "5", "--prune-runs"], 0);
    assert_eq!(report["sessions_pruned"], 0, "{report}");
    assert!(store.is_dir(), "a late session id in the event stream protects its store");
}

/// A Codex or Claude identity never enters Vibe session-store ownership, so a same-named store
/// is not protected by an unrelated executor's id.
#[test]
fn gc_keeps_codex_identities_out_of_vibe_session_ownership() {
    let f = gc_fixture();
    let id = f.launch("codex");
    // The fixture records the Codex thread id `native-1`; the identical Vibe session store
    // name must not be protected by it.
    let session = fs::read_to_string(f.dir(&id).join("thread-id")).unwrap();
    let session = session.trim();
    fs::write(f.dir(&id).join("vibe-session-save-dir"), f.state.join("vibe-sessions").to_str().unwrap()).unwrap();
    f.status("exited", "COMPLETED");
    assert_eq!(f.call(&["status", &id], 0)["data"]["observation"]["state"], "finished");
    let store = session_store(&f, session, Duration::from_secs(3600), false);

    let report = gc(&f, &["--older-than", "0s", "--keep", "0", "--prune-runs"], 0);
    assert_eq!(report["runs_pruned"], 1, "{report}");
    assert_eq!(report["sessions_pruned"], 1, "{report}");
    assert!(!store.exists(), "a codex thread id does not own a Vibe session store");
}

/// A settled Vibe run whose usage is already persisted, with no live worker to observe.
fn completed_vibe_run(f: &Fixture) -> String {
    let id = f.launch("vibe");
    let dir = f.dir(&id);
    fs::create_dir_all(dir.join("out")).unwrap();
    fs::write(dir.join("out/export.json"), vibe_export()).unwrap();
    f.status("exited", "COMPLETED");
    assert_eq!(f.call(&["status", &id], 0)["data"]["observation"]["state"], "finished");
    id
}
