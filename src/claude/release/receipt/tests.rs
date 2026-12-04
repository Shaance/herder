use super::*;
use std::cell::{Cell, RefCell};

const RUN: &str = "run-test";
const ATTEMPT: NonZeroU32 = NonZeroU32::MIN;

fn request(dir: &Path, source: Source) -> Request {
    Request { dir: dir.to_owned(), run_id: RUN.into(), attempt: ATTEMPT, source, native_id: "abc123".into(), pid: 23 }
}

fn run_observation(
    request: Request,
    stop: impl FnOnce() -> Result<()>,
    wait: impl FnOnce() -> Result<()>,
) -> Result<bool> {
    let (result, outcome) = observe(stop, wait);
    Observation::new(request, outcome).publish();
    result
}

fn lines(dir: &Path) -> String {
    historical_lines(dir, RUN, ATTEMPT).join("\n")
}

#[test]
fn caps_dispatches_without_rewriting_earlier_entries_or_changing_a_stop() {
    let root = tempfile::tempdir().unwrap();
    let path = receipt_path(root.path(), ATTEMPT);
    let calls = Cell::new(0);
    let mut previous = b"[]\n".to_vec();
    for n in 1..=5 {
        let source = if n == 1 { Source::AfterReport } else { Source::PressureSweep };
        assert!(
            run_observation(
                request(root.path(), source),
                || {
                    calls.set(calls.get() + 1);
                    Ok(())
                },
                || Ok(())
            )
            .unwrap()
        );
        let current = fs::read(&path).unwrap();
        if n == 5 {
            assert_eq!(current, previous);
        } else {
            assert!(current.starts_with(previous.strip_suffix(b"]\n").unwrap()));
        }
        previous = current;
    }
    assert_eq!(calls.get(), 5);
    let receipt = Receipt::read(&path, RUN, ATTEMPT).unwrap().unwrap();
    assert_eq!(receipt.entries.len(), 4);
    let display = lines(root.path());
    assert!(display.contains("after report: acknowledged; requested PID absence observed"));
    assert!(display.contains("pressure sweep: acknowledged; requested PID absence observed"));
    assert!(display.contains("receipt limit reached; later dispatches may be unrecorded"));
    assert!(display.contains("generation stopped: unknown; current liveness: unknown"));
    assert!(display.contains("coverage: lower bound"));
    assert!(!display.contains("abc123"));
    let newer = historical_lines(root.path(), RUN, NonZeroU32::new(2).unwrap()).join("\n");
    assert!(newer.contains("issuance and outcome unknown"));
    assert!(!newer.contains("acknowledged"));
}

#[test]
fn native_checks_and_lifecycle_unlock_precede_diagnostics() {
    let source = include_str!("../../release.rs");
    let candidate = source.split_once("    fn release(").unwrap().1.split_once("#[derive").unwrap().0;
    let (eligibility, observed) = candidate.split_once("let (result, outcome)").unwrap();
    for guard in ["allowed()?", "current.live(live.pid)", ".completed_at()", "nonempty_report_metadata"] {
        assert!(eligibility.contains(guard), "{guard}");
    }
    let stop = observed.find("process::query(").unwrap();
    let wait = observed.find("super::wait_for_exit(").unwrap();
    let drop_lock = observed.find("drop(lifecycle)").unwrap();
    let record = observed.find("record(receipt::Observation::new(").unwrap();
    assert!(
        observed.find("receipt::observe(").unwrap() < stop && stop < wait && wait < drop_lock && drop_lock < record
    );
    assert!(!observed[..stop].contains("fs::"));
    let sweep = source.split_once("fn sweep(").unwrap().1;
    assert!(sweep.contains("const MAX_RECEIPTS_PER_SWEEP: usize = 32;"));
    assert!(
        sweep.find("if observations.len() < MAX_RECEIPTS_PER_SWEEP").unwrap()
            < sweep.find("observations.push(observation)").unwrap()
    );
    assert!(sweep.find("if !pressure_active").unwrap() < sweep.find("observation.publish()").unwrap());
    assert!(sweep.find("observation.publish()").unwrap() < sweep.find("if !failures.is_empty()").unwrap());

    let calls = RefCell::new(vec!["final recheck"]);
    let (result, _) = observe(
        || {
            calls.borrow_mut().push("stop");
            Ok(())
        },
        || {
            calls.borrow_mut().push("wait");
            Ok(())
        },
    );
    assert!(result.unwrap());
    calls.borrow_mut().extend(["unlock", "write"]);
    let accepts = |order: &[&str]| order == ["final recheck", "stop", "wait", "unlock", "write"];
    assert!(accepts(&calls.borrow()));
    let mut early_writer = calls.into_inner();
    early_writer.swap(3, 4);
    assert!(!accepts(&early_writer));
}

#[test]
fn unavailable_receipt_skips_only_evidence() {
    let root = tempfile::tempdir().unwrap();
    let path = receipt_path(root.path(), ATTEMPT);
    let lock = try_receipt_lock(&path).unwrap().unwrap();
    let calls = Cell::new(0);
    let (result, outcome) = observe(
        || {
            calls.set(calls.get() + 1);
            Ok(())
        },
        || {
            calls.set(calls.get() + 1);
            Ok(())
        },
    );
    Observation::new(request(root.path(), Source::AfterReport), outcome).publish();
    assert!(result.unwrap());
    assert_eq!(calls.get(), 2);
    assert!(!path.exists());
    assert!(lines(root.path()).contains("coverage: lower bound"));
    drop(lock);

    // A separately scoped current attempt can exist before this deferred result
    // is published. The newer attempt still must not observe the old result.
    assert!(run_observation(request(root.path(), Source::PressureSweep), || Ok(()), || Ok(())).unwrap());
    let newer = historical_lines(root.path(), RUN, NonZeroU32::new(2).unwrap()).join("\n");
    assert!(newer.contains("issuance and outcome unknown"));
    assert!(!newer.contains("acknowledged"));
}

#[test]
fn interrupted_after_stop_leaves_no_evidence_of_issuance_or_outcome() {
    let root = tempfile::tempdir().unwrap();
    let calls = Cell::new(0);
    let interrupted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_observation(
            request(root.path(), Source::PressureSweep),
            || {
                calls.set(calls.get() + 1);
                Ok(())
            },
            || panic!("writer interrupted after the stop"),
        )
    }));
    assert!(interrupted.is_err());
    assert_eq!(calls.get(), 1);
    assert!(!receipt_path(root.path(), ATTEMPT).exists());
    assert!(lines(root.path()).contains("no historical release evidence; issuance and outcome unknown"));
    assert!(lines(root.path()).contains("coverage: lower bound"));
}

#[test]
fn native_and_wait_errors_remain_exact_without_persisting_diagnostics() {
    let root = tempfile::tempdir().unwrap();
    let token = "stderr /private/sentinel/path with report content";
    let native_error = || {
        crate::process::query(
            std::process::Command::new("/bin/sh").args(["-c", "printf '%s' \"$1\" >&2; exit 75", "fake-stop", token]),
            None,
        )
        .map(drop)
    };
    let error = run_observation(request(root.path(), Source::PressureSweep), native_error, || {
        panic!("wait must not follow a failed stop")
    })
    .unwrap_err();
    assert_eq!(error.to_string(), format!("exit Some(75): {token}"));
    let wait = run_observation(request(root.path(), Source::AfterReport), || Ok(()), || Err(anyhow::anyhow!(token)))
        .unwrap_err();
    assert_eq!(wait.to_string(), token);
    let display = lines(root.path());
    assert!(display.contains("pressure sweep: stop may have been delivered"));
    assert!(display.contains("after report: acknowledged; absence not observed"));
    assert!(!display.contains(token));
    let bytes = fs::read(receipt_path(root.path(), ATTEMPT)).unwrap();
    assert!(!String::from_utf8_lossy(&bytes).contains(token));
    let entries: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(entries[0]["reply"], serde_json::json!({"state": "error", "class": "exit", "exit_code": 75}));
}
