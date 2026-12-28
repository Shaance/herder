use super::durability::wait_file;
use super::*;
use std::{
    collections::BTreeMap,
    os::unix::ffi::OsStrExt,
    thread,
    time::{Duration, Instant},
};

fn setup() -> (Fixture, PathBuf) {
    let f = Fixture::new();
    fs::remove_file(f.bin.join("ps")).unwrap();
    let skills = std::env::var_os("HERDER_SKILLS_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("vendor/ai-skills"));
    let skills = std::path::absolute(skills).unwrap();
    assert!(
        skills.join("codex-implementer/scripts/launch_classic.sh").is_file(),
        "contract tests require the vendored scripts or HERDER_SKILLS_DIR pointing to a skills directory"
    );
    let jq = std::env::split_paths(&std::env::var_os("PATH").unwrap())
        .map(|p| p.join("jq"))
        .find(|p| p.is_file())
        .expect("contract tests require jq");
    fs::remove_file(f.bin.join("jq")).unwrap();
    std::os::unix::fs::symlink(jq, f.bin.join("jq")).unwrap();
    let brief = [
        "task",
        "workstream_contract",
        "implementation_authority",
        "action_safety",
        "default_follow_through_policy",
        "verification_loop",
        "economy_contract",
        "structured_output_contract",
    ]
    .map(|tag| format!("<{tag}>Test only. Authorized paths: none. Do not commit or push.</{tag}>\n"))
    .concat();
    f.write("brief.md", &brief);
    (f, skills)
}

fn call(f: &Fixture, skills: &Path, args: &[&str]) -> (i32, Value) {
    let out = f.cmd().env("HERDER_SKILLS_DIR", skills).args(args).arg("--json").output().unwrap();
    (out.status.code().unwrap(), serde_json::from_slice(&out.stdout).unwrap())
}

#[test]
fn embedded_scripts_run_dispatch_lint_launch_status_and_verify() {
    let (f, _) = setup();
    let home = f.root.join("empty-home");
    fs::create_dir(&home).unwrap();
    f.executable(
        &f.bin.join("codex"),
        r#"printf '%s\n' "$@" > "$HERDER_STATE_DIR/worker-args"
while [ "$#" -gt 0 ]; do
    if [ "$1" = -o ]; then shift; echo 'stub report' > "$1"; break; fi
    shift
done
echo '{"type":"thread.started","thread_id":"stub-thread"}'
echo '{"type":"turn.completed"}'"#,
    );
    let call = |args: &[&str]| {
        let out = f.cmd().env_remove("HERDER_SKILLS_DIR").env("HOME", &home).args(args).arg("--json").output().unwrap();
        (out.status.code().unwrap(), serde_json::from_slice::<Value>(&out.stdout).unwrap())
    };
    f.write("invalid.md", "A plain brief.\n");
    let invalid = f.root.join("invalid.md");
    let (code, rejected) =
        call(&["dispatch", "--executor", "codex", "--repo", ".", "--brief", invalid.to_str().unwrap()]);
    assert_eq!(code, 1, "{rejected}");
    assert!(rejected["error"].as_str().unwrap().contains("missing required blocks"), "{rejected}");

    let brief = f.root.join("brief.md");
    let (code, dispatch) = call(&[
        "dispatch",
        "--executor",
        "codex",
        "--mode",
        "review",
        "--repo",
        ".",
        "--brief",
        brief.to_str().unwrap(),
        "--path",
        ".",
        "--model",
        "stub-model",
        "--effort",
        "medium",
    ]);
    assert_eq!(code, 0, "{dispatch}");
    assert_eq!(dispatch["data"]["launch_error"], Value::Null, "{dispatch}");
    let id = dispatch["data"]["run_id"].as_str().unwrap();
    let worker_args = || fs::read_to_string(f.state.join("worker-args")).unwrap();
    assert_eq!(f.record(id)["extra"], json!(["--sandbox", "read-only"]));
    let settings = "--model\nstub-model\n-c\nmodel_reasoning_effort=medium\n--sandbox\nread-only\n";
    let args = worker_args();
    assert!(args.contains(settings), "{args}");
    assert_eq!(args.lines().filter(|arg| *arg == "--sandbox").count(), 1, "{args}");
    let (code, report) = call(&["report", id]);
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["data"]["observation"]["state"], "finished", "{report}");
    assert!(report["data"]["report"]["content"].as_str().unwrap().contains("stub report"));
    let (code, verified) = call(&["verify", id]);
    assert_eq!(code, 1, "{verified}");
    let checks = &verified["data"]["run"]["verifications"][0]["checks"];
    assert!(checks[0]["output"].as_str().unwrap().starts_with("no new changes"), "{verified}");
    let check = &checks[1];
    assert_eq!(check["command"], "collect_evidence.sh");
    assert_eq!(check["exit_code"], 0);
    assert!(check["output"].as_str().unwrap().contains("worktree status"));

    for attempt in [2, 3] {
        let (code, resumed) = call(&["resume", id, "--brief", brief.to_str().unwrap()]);
        assert_eq!(code, 0, "{resumed}");
        assert_eq!(resumed["data"]["run"]["attempt"], attempt);
        assert_eq!(f.record(id)["requested_effort"], "medium");
        assert_eq!(f.record(id)["extra"], json!(["--sandbox", "read-only"]));
        let args = worker_args();
        assert!(
            args.contains(&format!(
                "{settings}-o\n{}/final{attempt}.md\nresume\nstub-thread\n-\n",
                f.dir(id).display()
            )),
            "{args}"
        );
        assert_eq!(args.lines().filter(|arg| *arg == "--sandbox").count(), 1, "{args}");
    }

    // Older Codex review records lack a sandbox in their saved extras.
    let mut legacy = f.record(id);
    legacy["extra"] = json!([]);
    legacy.as_object_mut().unwrap().remove("requested_effort");
    fs::write(f.dir(id).join("run.json"), serde_json::to_vec(&legacy).unwrap()).unwrap();
    let (code, resumed) = call(&["resume", id, "--brief", brief.to_str().unwrap()]);
    assert_eq!(code, 0, "{resumed}");
    let args = worker_args();
    assert!(args.contains("\n--sandbox\nworkspace-write\n"), "{args}");
}

#[test]
fn real_launch_and_status_scripts_accept_stub_executors() {
    for executor in ["codex", "vibe"] {
        let (f, skills) = setup();
        let body = if executor == "codex" {
            r#"import os,sys,pathlib
args=sys.argv
pathlib.Path(os.environ['HERDER_STATE_DIR'], 'worker-args').write_text('\n'.join(args))
pathlib.Path(args[args.index('-o')+1]).write_text('stub report')
print('{"type":"thread.started","thread_id":"stub-thread"}')
print('{"type":"turn.completed"}')"#
        } else {
            r#"import os,sys,pathlib,json
args=sys.argv; out=pathlib.Path(args[args.index('--output-dir')+1]); out.mkdir()
pathlib.Path(os.environ['HERDER_STATE_DIR'], 'worker-args').write_text('\n'.join(args))
(out/'export.json').write_text(json.dumps({'outcome':'finished','config':{'active_model':'stub','models':{'stub':{'name':'stub','thinking':'high'}}}}))
print('{"sessionId":"stub-session"}')
print('{"type":"message","role":"assistant","content":[{"type":"text","text":"stub report"}]}')"#
        };
        fs::write(stub_body(&f.bin.join(executor)), format!("#!/usr/bin/python3\n{body}\n")).unwrap();
        let mode = if executor == "codex" { "direct" } else { "review" };
        let brief = f.root.join("brief.md");
        let args =
            ["dispatch", "--executor", executor, "--mode", mode, "--repo", ".", "--brief", brief.to_str().unwrap()];
        let (code, dispatch) = call(&f, &skills, &args);
        assert_eq!(code, 0, "{dispatch}");
        let id = dispatch["data"]["run_id"].as_str().unwrap();
        assert_eq!(f.record(id)["extra"], json!([]));
        let args = fs::read_to_string(f.state.join("worker-args")).unwrap();
        if executor == "codex" {
            assert!(args.contains("\n--sandbox\nworkspace-write\n"), "{args}");
        } else {
            assert!(args.lines().any(|arg| arg == "--auto-approve"), "{args}");
            assert!(!args.contains("--sandbox"), "{args}");
        }
        let (code, report) = call(&f, &skills, &["report", id]);
        assert_eq!(code, 0, "{report}");
        assert_eq!(report["data"]["observation"]["state"], "finished");
        assert!(report["data"]["report"]["content"].as_str().unwrap().contains("stub report"));
    }
}

#[test]
fn real_codex_partial_stream_and_failed_report_preserve_truth() {
    let (f, skills) = setup();
    fs::write(
        stub_body(&f.bin.join("codex")),
        r#"#!/usr/bin/python3
import os,sys,time,pathlib
hold = pathlib.Path(os.environ['HERDER_STATE_DIR']) / 'hold-partial'
pathlib.Path(sys.argv[sys.argv.index('-o')+1]).write_text('partial report')
sys.stdout.write('{"type":"thread.started","thread_id":"stub-thread"}\n{"type":')
sys.stdout.flush()
while hold.exists():
    time.sleep(0.02)
if hold.parent.is_dir():
    print('"turn.failed","error":{"message":"failed after report"}}', flush=True)
    (hold.parent / 'stream-complete').touch()
"#,
    )
    .unwrap();
    f.write("state/hold-partial", "");
    let (code, dispatch) = call(
        &f,
        &skills,
        &["dispatch", "--executor", "codex", "--repo", ".", "--brief", f.root.join("brief.md").to_str().unwrap()],
    );
    assert_eq!(code, 0, "accepted partial JSONL must survive: {dispatch}");
    fs::remove_file(f.state.join("hold-partial")).unwrap();
    wait_file(&f.state.join("stream-complete"));
    let id = dispatch["data"]["run_id"].as_str().unwrap();
    let (code, report) = call(&f, &skills, &["report", id]);
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["data"]["observation"]["state"], "failed");
    assert_eq!(report["data"]["report"]["content"], "partial report");

    let recipe = include_str!("../../skill/SKILL.md")
        .split("\n## ")
        .find(|section| section.starts_with("Codex runs from a background coordinator\n"))
        .and_then(|section| section.split_once("\n```sh\n"))
        .and_then(|(_, fenced)| fenced.split_once("\n```\n"))
        .map(|(recipe, _)| recipe)
        .expect("background coordinator shell recipe");
    let herder_dir = Path::new(env!("CARGO_BIN_EXE_herder")).parent().unwrap();
    let path = std::env::join_paths([herder_dir, &f.bin, Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let out = Command::new("sh")
        .args(["-ec", recipe])
        .current_dir(&f.repo)
        .env("HERDER_STATE_DIR", &f.state)
        .env("HERDER_SKILLS_DIR", &skills)
        .env("PATH", path)
        .env("run", id)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(1), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
    assert!(stdout.contains("partial report"), "{stdout}");
}

#[test]
fn real_status_scripts_report_stream_age_and_running_command() {
    for executor in ["codex", "vibe"] {
        let (f, skills) = setup();
        let events = if executor == "codex" {
            r#"{"type":"thread.started","thread_id":"stub-thread"}\n{"type":"item.started","item":{"id":"i1","type":"command_execution","command":"stub-long-command"}}"#
        } else {
            r#"{"sessionId":"stub-session"}"#
        };
        f.write("state/hold-worker", "");
        let body = format!(
            "import os,pathlib,time\nprint('{events}', flush=True)\n\
             hold = pathlib.Path(os.environ['HERDER_STATE_DIR']) / 'hold-worker'\n\
             while hold.exists():\n    time.sleep(0.02)"
        );
        fs::write(stub_body(&f.bin.join(executor)), format!("#!/usr/bin/python3\n{body}\n")).unwrap();
        let (code, dispatch) = call(
            &f,
            &skills,
            &["dispatch", "--executor", executor, "--repo", ".", "--brief", f.root.join("brief.md").to_str().unwrap()],
        );
        assert_eq!(code, 0, "{dispatch}");
        let id = dispatch["data"]["run_id"].as_str().unwrap();
        let (code, status) = call(&f, &skills, &["status", id]);
        let (wait_code, wait) = call(&f, &skills, &["wait", id, "--timeout", "0"]);
        fs::remove_file(f.state.join("hold-worker")).unwrap();
        assert_eq!(wait_code, 1, "{wait}");
        let entry = &wait["data"]["runs"][0];
        assert_eq!(entry["state"], "running");
        assert_eq!(entry["progress"]["kind"], if executor == "codex" { "command_started" } else { "session_opened" });
        assert!(entry["progress"]["age_seconds"].as_u64().is_some());
        assert!(!wait.to_string().contains("stub-long-command"));
        assert_eq!(code, 0, "{status}");
        assert_eq!(status["data"]["observation"]["state"], "running", "{status}");
        let evidence = status["data"]["observation"]["evidence"].as_str().unwrap();
        let age = evidence.split_whitespace().find_map(|t| t.strip_prefix("stream_age_s=")).unwrap_or("");
        assert!(age.parse::<u64>().is_ok(), "{evidence}");
        if executor == "codex" {
            assert!(evidence.contains("running_command: stub-long-command"), "{evidence}");
        }
    }
}

#[test]
fn bundled_status_requires_jq_before_touching_executor_evidence() {
    let f = Fixture::new();
    let tools = f.root.join("path without jq");
    fs::create_dir(&tools).unwrap();
    let host_path = std::env::var_os("PATH").unwrap();
    let host_tool = |name| {
        std::env::split_paths(&host_path)
            .map(|dir| dir.join(name))
            .find(|file| file.is_file())
            .unwrap_or_else(|| panic!("missing contract fixture tool {name}"))
    };
    for name in ["bash", "cat", "grep", "head", "perl", "ps", "sort", "tail", "tr", "uniq", "wc"] {
        std::os::unix::fs::symlink(host_tool(name), tools.join(name)).unwrap();
    }
    let call = |args: &[&str], use_override: bool| {
        let mut cmd = f.cmd();
        if !use_override {
            cmd.env_remove("HERDER_SKILLS_DIR");
        }
        let out = cmd.env("PATH", &tools).args(args).arg("--json").output().unwrap();
        (out.status.code(), serde_json::from_slice::<Value>(&out.stdout).unwrap())
    };
    let mut runs = Vec::new();
    for executor in ["codex", "vibe"] {
        let id = f.launch(executor);
        let dir = f.dir(&id);
        let final_path = dir.join("final.md");
        fs::write(&final_path, "saved report\n").unwrap();
        if executor == "codex" {
            fs::write(dir.join("events.jsonl"), "{\"type\":\"turn.failed\"}\n").unwrap();
        } else {
            fs::create_dir(dir.join("out")).unwrap();
            fs::write(dir.join("out/export.json"), r#"{"outcome":"finished","config":{"active_model":"stub","models":{"stub":{"name":"stub","thinking":"high"}}}}"#).unwrap();
            fs::write(dir.join("events.jsonl"), "{\"type\":\"message\",\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"saved report\"}]}\n").unwrap();
        }
        for args in [vec!["status", &id], vec!["status", &id, "--repo", "."]] {
            let (code, response) = call(&args, false);
            assert_eq!(code, Some(0), "{response}");
            let observation = &response["data"]["observation"];
            assert_eq!(observation["state"], "unknown", "{response}");
            assert_eq!(observation["cause"], "query_failed", "{response}");
            assert!(observation["evidence"].as_str().unwrap().contains("requires jq on PATH"), "{response}");
        }
        let (code, wait) = call(&["wait", "--run-dir", dir.to_str().unwrap(), "--timeout", "0"], true);
        assert_eq!(code, Some(1), "{wait}");
        assert!(wait["error"].as_str().unwrap().contains("requires jq on PATH"), "{wait}");
        assert_eq!(fs::read_to_string(final_path).unwrap(), "saved report\n");

        f.status("exited", "COMPLETED");
        let (code, overridden) = call(&["status", &id], true);
        assert_eq!(code, Some(0), "{overridden}");
        assert_eq!(overridden["data"]["observation"]["state"], "finished", "{overridden}");
        runs.push((id, if executor == "codex" { "failed" } else { "finished" }));
    }
    std::os::unix::fs::symlink(host_tool("jq"), tools.join("jq")).unwrap();
    for (id, expected) in runs {
        let (code, status) = call(&["status", &id], false);
        assert_eq!(code, Some(0), "{status}");
        assert_eq!(status["data"]["observation"]["state"], expected, "{status}");
    }
}

fn run_directory_snapshot(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let mut snapshot = BTreeMap::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let path = entry.path();
            let contents = if entry.file_type().unwrap().is_dir() {
                directories.push(path.clone());
                None
            } else {
                Some(fs::read(&path).unwrap())
            };
            snapshot.insert(path.strip_prefix(root).unwrap().to_owned(), contents);
        }
    }
    snapshot
}

#[test]
fn real_codex_status_recovers_late_identity() {
    let (f, skills) = setup();
    fs::write(f.skills.join("gate"), "").unwrap();
    let dispatch = f.dispatch("codex", &["--goal", "release"], 0);
    let id = dispatch["data"]["run_id"].as_str().unwrap();
    fs::write(
        f.dir(id).join("events.jsonl"),
        "{\"type\":\"thread.started\",\"thread_id\":\"late-thread\"}\n{\"type\":\"turn.completed\"}\n",
    )
    .unwrap();
    fs::write(f.dir(id).join("stderr.log"), "").unwrap();
    fs::write(f.dir(id).join("final.md"), "report").unwrap();
    let before = run_directory_snapshot(&f.dir(id));

    let work =
        Fixture::call_with(f.cmd().env_remove("HERDER_SKILLS_DIR"), &["work", "show", "release", "--repo", "."], 0);
    assert_eq!(work["data"]["runs"][0]["id"], id);
    assert_eq!(work["data"]["runs"][0]["dispatch_confirmed"], false);
    assert_eq!(work["data"]["runs"][0]["observation"], json!({"state":"unknown","cause":"unconfirmed"}));
    assert!(!f.dir(id).join("thread-id").exists());
    assert_eq!(run_directory_snapshot(&f.dir(id)), before);

    let (code, status) = call(&f, &skills, &["status", id]);
    assert_eq!(code, 0);
    assert_eq!(status["data"]["run"]["launch"]["native"]["thread_id"], "late-thread");
    assert_eq!(status["data"]["observation"]["state"], "finished");
}

#[test]
fn work_show_does_not_materialize_executor_reports() {
    for executor in ["vibe", "agy"] {
        let (f, _) = setup();
        let mut launch = vec!["--goal", "release"];
        if executor == "agy" {
            launch.extend(["--model", AGY_MODEL]);
        }
        let dispatch = f.dispatch(executor, &launch, 0);
        let id = dispatch["data"]["run_id"].as_str().unwrap();
        let dir = f.dir(id);
        let report = dir.join("final.md");
        if executor == "vibe" {
            fs::create_dir_all(dir.join("out")).unwrap();
            fs::write(
                dir.join("out/export.json"),
                r#"{"outcome":"finished","config":{"active_model":"stub","models":{"stub":{"name":"stub","thinking":"high"}}}}"#,
            )
            .unwrap();
            fs::write(
                dir.join("events.jsonl"),
                concat!(
                    r#"{"type":"message","role":"assistant","content":[{"type":"text","text":"private report"}]}"#,
                    "\n"
                ),
            )
            .unwrap();
        } else {
            fs::write(
                dir.join("events.jsonl"),
                concat!(r#"{"event":"result","result":{"status":"SUCCESS","response":"private report"}}"#, "\n"),
            )
            .unwrap();
        }

        let before = run_directory_snapshot(&dir);
        let call = |args: &[&str]| Fixture::call_with(f.cmd().env_remove("HERDER_SKILLS_DIR"), args, 0);
        assert!(!report.exists());
        let work = call(&["work", "show", "release", "--repo", "."]);
        assert_eq!(work["data"]["runs"][0]["id"], id, "{executor}: {work}");
        assert_eq!(work["data"]["runs"][0]["observation"]["state"], "finished", "{executor}: {work}");
        assert!(!work.to_string().contains("private report"), "{executor}: {work}");
        assert!(!report.exists(), "work show wrote a {executor} report");
        assert_eq!(run_directory_snapshot(&dir), before, "work show changed the {executor} run directory");

        let legacy_override = f.call(&["work", "show", "release", "--repo", "."], 0);
        assert_eq!(legacy_override["data"]["runs"][0]["observation"]["state"], "finished", "{executor}");
        assert!(!report.exists(), "work show let the {executor} override write a report");
        assert_eq!(run_directory_snapshot(&dir), before, "work show changed the {executor} run directory");

        let status = call(&["status", "--repo", ".", id]);
        assert_eq!(status["data"]["observation"]["state"], "finished", "{executor}: {status}");
        assert_eq!(fs::read_to_string(report).unwrap().trim_end(), "private report");
    }
}

#[test]
fn real_status_scripts_reject_recycled_pids() {
    for executor in ["codex", "vibe"] {
        let (f, skills) = setup();
        let id = f.launch(executor);
        let mut unrelated = Command::new("/bin/cat").stdin(std::process::Stdio::piped()).spawn().unwrap();
        let mut record = f.record(&id);
        record["launch"]["native"]["pid"] = json!(unrelated.id());
        fs::write(f.dir(&id).join("run.json"), record.to_string()).unwrap();
        fs::write(f.dir(&id).join("run.pid"), unrelated.id().to_string()).unwrap();
        fs::write(f.dir(&id).join("events.jsonl"), "").unwrap();
        fs::write(f.dir(&id).join("stderr.log"), "").unwrap();
        let (code, status) = call(&f, &skills, &["status", &id]);
        assert!(unrelated.wait().unwrap().success());
        assert_eq!(code, 0);
        assert_ne!(status["data"]["observation"]["state"], "running", "{status}");
    }
}

#[test]
fn codex_status_preserves_saved_result_when_unrelated_pid_cannot_be_signaled() {
    let (f, _) = setup();
    // Signal zero checks access without affecting PID 1. Root environments use a controlled check.
    let pid_one_denied = unsafe { libc::geteuid() != 0 && libc::kill(1, 0) == -1 }
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    let pid = if pid_one_denied { 1 } else { std::process::id() };
    let shell_env = f.root.join("signal-zero-denied.sh");
    if !pid_one_denied {
        fs::write(&shell_env, "kill() { return 1; }\n").unwrap();
    }

    let dispatch = f.dispatch("codex", &["--goal", "release"], 0);
    let id = dispatch["data"]["run_id"].as_str().unwrap();
    let dir = f.dir(id);
    let mut run = f.record(id);
    run["launch"]["native"]["pid"] = json!(pid);
    fs::write(dir.join("run.json"), run.to_string()).unwrap();
    fs::write(dir.join("run.pid"), pid.to_string()).unwrap();
    fs::write(dir.join("events.jsonl"), "{\"type\":\"turn.completed\"}\n").unwrap();
    fs::write(dir.join("stderr.log"), "").unwrap();
    fs::write(dir.join("final.md"), "saved result").unwrap();
    let before = run_directory_snapshot(&dir);
    let call = |args: &[&str]| {
        let mut command = f.cmd();
        command.env_remove("HERDER_SKILLS_DIR").env_remove("BASH_ENV");
        // Keep rollout lookup away from any real Codex home so usage stays deterministically unknown.
        command.env("CODEX_HOME", f.root.join("no-codex-home"));
        if !pid_one_denied {
            command.env("BASH_ENV", &shell_env);
        }
        Fixture::call_with(&mut command, args, 0)
    };

    let native_args_readable = pid_one_denied
        && Command::new("/bin/ps").args(["-p", "1", "-o", "args="]).output().is_ok_and(|output| {
            output.status.success() && output.stdout.iter().any(|byte| !byte.is_ascii_whitespace())
        });
    if !native_args_readable {
        f.executable(&f.bin.join("ps"), "echo /fixture/unrelated-process");
    }
    let shown = call(&["work", "show", "release", "--repo", "."]);
    assert_eq!(shown["data"]["runs"][0]["observation"]["state"], "finished", "{shown}");
    let status = call(&["status", id]);
    assert_eq!(status["data"]["observation"]["state"], "finished", "{status}");
    // The writable status observation records the attempt's usage as explicitly unknown;
    // every other file, and every other run.json key, stays byte-identical.
    let settled = run_directory_snapshot(&dir);
    assert_eq!(settled.len(), before.len());
    for (path, contents) in &before {
        if path != Path::new("run.json") {
            assert_eq!(settled.get(path), Some(contents), "{path:?}");
        }
    }
    let before_run: Value =
        serde_json::from_slice(before.get(Path::new("run.json")).unwrap().as_ref().unwrap()).unwrap();
    let settled_run: Value =
        serde_json::from_slice(settled.get(Path::new("run.json")).unwrap().as_ref().unwrap()).unwrap();
    let mut expected_run = before_run;
    // The usage-less turn.completed is malformed evidence, so usage stays explicitly unknown.
    expected_run["attempt_usage"] =
        json!([{"attempt": 1, "source": "codex_events", "unknown_reason": "malformed_usage_stream"}]);
    assert_eq!(settled_run, expected_run);

    f.executable(&f.bin.join("ps"), "echo 'ps: permission denied' >&2\nexit 1");
    let shown = call(&["work", "show", "release", "--repo", "."]);
    assert_eq!(shown["data"]["runs"][0]["observation"], json!({"state":"unknown","cause":"query_failed"}));
    let status = call(&["status", id]);
    assert_eq!(status["data"]["observation"]["state"], "unknown", "{status}");
    assert_eq!(status["data"]["observation"]["cause"], "unrecognized_status");
    assert_eq!(run_directory_snapshot(&dir), settled);
}

#[test]
fn brief_lint_allows_review_questions_about_new_types() {
    let (f, skills) = setup();
    f.script(
        "implementer-core",
        "check_brief",
        &format!("exec bash '{}' \"$@\"", skills.join("implementer-core/scripts/check_brief.sh").display()),
    );
    let brief = fs::read_to_string(f.root.join("brief.md")).unwrap();
    f.write("brief.md", &format!("{brief}\nIs each new type necessary?\n"));
    let direct = f.dispatch("codex", &["--mode", "direct"], 1);
    assert!(direct["error"].as_str().unwrap().contains("Rejected alternative:"));
    f.dispatch("codex", &["--mode", "review"], 0);
}

#[test]
fn real_linter_accepts_generated_handoff_prompt_and_rejects_plain_dispatch() {
    let (f, skills) = setup();
    fs::write(
        stub_body(&f.bin.join("codex")),
        r#"#!/usr/bin/python3
import sys,pathlib
args=sys.argv
pathlib.Path(args[args.index('-o')+1]).write_text('stub report')
print('{"type":"thread.started","thread_id":"stub-thread"}')
print('{"type":"turn.completed"}')"#,
    )
    .unwrap();
    // A plain continuation document, including surface-check trigger words.
    let doc = "# Continuation\n\nPlain context: keep the rename, finish tests. New flag discussion deferred.\n";
    f.write("HANDOFF.md", doc);
    let brief = f.root.join("HANDOFF.md");
    let brief = brief.to_str().unwrap();
    let (code, handoff) = call(&f, &skills, &["handoff", "--executor", "codex", "--repo", ".", "--brief", brief]);
    assert_eq!(code, 0, "{handoff}");
    let id = handoff["data"]["run_id"].as_str().unwrap();
    let input = fs::read_to_string(f.dir(id).join("input.md")).unwrap();
    assert!(input.contains(doc), "{input}");
    for block in ["<task>", "<action_safety>", "<default_follow_through_policy>", "<structured_output_contract>"] {
        assert!(input.contains(block), "{block}");
    }
    // Review mode passes the real linter too and keeps the generated input read-only.
    let (code, review) =
        call(&f, &skills, &["handoff", "--executor", "codex", "--mode", "review", "--repo", ".", "--brief", brief]);
    assert_eq!(code, 0, "{review}");
    let review_id = review["data"]["run_id"].as_str().unwrap();
    assert!(fs::read_to_string(f.dir(review_id).join("input.md")).unwrap().contains("read-only"));
    // Ordinary dispatch still rejects the same plain document with the real linter.
    let (code, rejected) = call(&f, &skills, &["dispatch", "--executor", "codex", "--repo", ".", "--brief", brief]);
    assert_eq!(code, 1, "{rejected}");
    assert!(rejected["error"].as_str().unwrap().contains("missing required blocks"), "{rejected}");
    assert_eq!(f.call(&["ls"], 0)["data"]["runs"].as_array().unwrap().len(), 2);
}

#[test]
fn checked_dispatch_waits_for_a_live_stub_worker_and_verifies_through_vendored_scripts() {
    let (f, skills) = setup();
    f.write("state/hold", "");
    f.executable(
        &f.bin.join("codex"),
        r#"while [ "$1" != -o ]; do shift; done
report=$2
printf '%s\n' '{"type":"thread.started","thread_id":"stub-thread"}' '{"type":"turn.started"}'
touch "$HERDER_STATE_DIR/worker-entered"
while test -f "$HERDER_STATE_DIR/hold"; do sleep 0.02; done
printf '%s\n' 'stub report' > "$report"
printf '%s\n' '{"type":"turn.completed"}'"#,
    );
    let child = f
        .cmd()
        .env("HERDER_SKILLS_DIR", &skills)
        .args(["dispatch", "--executor", "codex", "--name", "checked", "--repo", ".", "--brief"])
        .arg(f.root.join("brief.md"))
        .args([
            "--path",
            "generated/",
            "--check",
            "test -s \"$HERDER_STATE_DIR\"/runs/*/final.md && touch \"$HERDER_STATE_DIR/checked\"",
            "--check-timeout",
            "10",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_file(&f.state.join("worker-entered"));
    // The worker emits events before the launch gate records its accepted identity.
    let run_dir = fs::read_dir(f.state.join("runs")).unwrap().next().unwrap().unwrap();
    let id = run_dir.file_name();
    let id = id.to_str().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while f.record(id)["launch"]["state"] == "starting" && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let (wait_code, wait) = call(&f, &skills, &["wait", "checked", "--timeout", "1"]);
    let checked_while_running = f.state.join("checked").exists();
    // A real Git status stream must exceed the pipe buffer to cover the previous SIGPIPE.
    fs::create_dir(f.repo.join("generated")).unwrap();
    for index in 0..1600 {
        fs::write(f.repo.join(format!("generated/changed-worker-output-{index:04}.txt")), "").unwrap();
    }
    fs::remove_file(f.state.join("hold")).unwrap();

    let out = child.wait_with_output().unwrap();
    assert_eq!(wait_code, 1, "{wait}");
    assert_eq!(wait["data"]["runs"][0]["id"], id, "{wait}");
    assert_eq!(wait["data"]["runs"][0]["state"], "running", "{wait}");
    assert_eq!(wait["data"]["runs"][0]["progress"]["kind"], "turn_started", "{wait}");
    assert!(!checked_while_running);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8(out.stdout).unwrap(), format!("{id}\tchecked\n"));
    assert!(String::from_utf8(out.stderr).unwrap().contains("PASS  checked  attempt 1"));
    assert!(f.state.join("checked").exists());
    let record = f.record(id);
    assert_eq!(record["verifications"][0]["verdict"], "pass");
    let collector = record["verifications"][0]["checks"][1]["output"].as_str().unwrap();
    assert_eq!(collector.lines().filter(|line| line.starts_with("?? generated/")).count(), 40);
}

#[test]
fn exact_wait_finds_a_live_worker_launched_through_a_state_alias() {
    let (f, _) = setup();
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let under_tmp = tmp.path().join("custom state");
    fs::create_dir(&under_tmp).unwrap();
    let alias = f.root.join("state-alias");
    std::os::unix::fs::symlink(&f.state, &alias).unwrap();
    let decoy_store = f.root.join("different state");
    fs::create_dir(&decoy_store).unwrap();
    f.script("codex-implementer", "status_classic", "touch \"$HERDER_SKILLS_DIR/decoy-called\"; exit 1");
    f.executable(
        &f.bin.join("rex"),
        "test -z \"${OSC7577_TOKEN+x}\"; printf '%s\\n' \"$@\" > \"$HERDER_STATE_DIR/rex-args\"",
    );
    f.executable(
        &f.bin.join("codex"),
        r#"test -z "${OSC7577_TOKEN+x}"
root=$(cd "$HERDER_STATE_DIR" && pwd -P)
printf '%s\n' "$@" > "$root/worker-argv"
while [ "$1" != -o ]; do shift; done
report=$2
printf '%s\n' '{"type":"thread.started","thread_id":"stub-thread"}'
while test -f "$root/hold"; do sleep 0.02; done
printf '%s\n' 'completed report' > "$report"
printf '%s\n' '{"type":"turn.completed"}'
touch "$root/worker-exiting""#,
    );
    for state in [&under_tmp, &alias] {
        let canonical = state.canonicalize().unwrap();
        fs::write(canonical.join("hold"), "").unwrap();
        let out = f
            .cmd()
            .env_remove("HERDER_SKILLS_DIR")
            .env("HERDER_STATE_DIR", state)
            .env("OSC7577_TOKEN", "fixture-token-only-for-test")
            .args(["dispatch", "--executor", "codex", "--repo", ".", "--pane", "--json", "--brief"])
            .arg(f.root.join("brief.md"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        let dispatch: Value = serde_json::from_slice(&out.stdout).unwrap();
        let id = dispatch["data"]["run_id"].as_str().unwrap();
        let dir = canonical.join("runs").join(id);
        let worker = fs::read_to_string(canonical.join("worker-argv")).unwrap();
        assert!(worker.lines().any(|arg| Path::new(arg) == state.join("runs").join(id).join("final.md")));
        let pane = fs::read_to_string(canonical.join("rex-args")).unwrap();
        assert!(pane.ends_with(&format!(
            "\n--\n{}\nwait\n--run-dir\n{}\n",
            env!("CARGO_BIN_EXE_herder"),
            dir.display()
        )));

        let wait = || {
            let out = f
                .cmd()
                .env("HERDER_STATE_DIR", &decoy_store)
                .env("OSC7577_TOKEN", "fixture-token-only-for-test")
                .args(["wait", "--json", "--timeout", "0", "--run-dir"])
                .arg(&dir)
                .output()
                .unwrap();
            assert_eq!(out.status.code(), Some(1), "{out:?}");
            serde_json::from_slice::<Value>(&out.stdout).unwrap()
        };
        assert_eq!(wait()["data"]["runs"][0]["state"], "running");
        if state == &alias {
            fs::remove_file(&alias).unwrap();
            std::os::unix::fs::symlink(&decoy_store, &alias).unwrap();
            let observed = wait();
            assert_eq!(observed["data"]["runs"][0]["state"], "unknown");
            assert_eq!(observed["data"]["runs"][0]["progress"]["cause"], "identity_mismatch");
            fs::remove_file(&alias).unwrap();
            std::os::unix::fs::symlink(&f.state, &alias).unwrap();
        }
        assert!(!f.skills.join("decoy-called").exists());
        fs::remove_file(canonical.join("hold")).unwrap();
        wait_file(&canonical.join("worker-exiting"));
        if state == &alias {
            let finished = || f.call(&["wait", "--run-dir", dir.to_str().unwrap(), "--timeout", "2"], 0);
            assert_eq!(finished()["data"]["runs"][0]["state"], "finished");
            fs::remove_file(canonical.join("worker-exiting")).unwrap();
            fs::write(canonical.join("hold"), "").unwrap();
            let resumed = f
                .cmd()
                .env_remove("HERDER_SKILLS_DIR")
                .env("HERDER_STATE_DIR", &canonical)
                .args(["resume", id, "--json", "--brief"])
                .arg(f.root.join("brief.md"))
                .output()
                .unwrap();
            assert!(resumed.status.success(), "{resumed:?}");
            let mut record = f.record(id);
            assert_eq!(record["attempt"], 2);
            assert_eq!(record["resume_worker_dir"], json!(dir));
            assert_eq!(wait()["data"]["runs"][0]["state"], "running");

            // An attempt started before the new field still has its own launch receipt.
            record.as_object_mut().unwrap().remove("resume_worker_dir");
            fs::write(dir.join("run.json"), record.to_string()).unwrap();
            assert_eq!(wait()["data"]["runs"][0]["state"], "running");
            fs::remove_file(dir.join("launch2.log")).unwrap();
            assert_eq!(wait()["data"]["runs"][0]["state"], "unknown");

            fs::remove_file(canonical.join("hold")).unwrap();
            wait_file(&canonical.join("worker-exiting"));
            assert_eq!(finished()["data"]["runs"][0]["state"], "finished");
            let ordinary = f
                .cmd()
                .env_remove("HERDER_SKILLS_DIR")
                .env("HERDER_STATE_DIR", &alias)
                .args(["wait", id])
                .output()
                .unwrap();
            assert!(ordinary.status.success(), "{ordinary:?}");
            let original_report_path = alias.join("runs").join(id).join("final2.md");
            assert!(String::from_utf8(ordinary.stdout).unwrap().contains(original_report_path.to_str().unwrap()));
        }
    }
}

#[test]
fn wait_run_dir_soft_deadline_honors_embedded_script_isolation() {
    let (f, _) = setup();
    fs::remove_file(f.bin.join("kill")).unwrap();
    f.executable(
        &f.bin.join("codex"),
        r#"trap 'exit 143' TERM
resume=0
report=""
while [ $# -gt 0 ]; do
  case "$1" in
    -o) report="$2"; shift 2;;
    resume) resume=1; shift;;
    *) shift;;
  esac
done
printf '%s\n' '{"type":"thread.started","thread_id":"stub-thread"}'
if [ "$resume" -eq 1 ]; then
  printf '%s\n' 'embedded wrap-up report' > "$report"
  printf '%s\n' '{"type":"turn.completed"}'
  exit 0
fi
i=0
while [ "$i" -lt 400 ]; do sleep 0.05; i=$((i + 1)); done"#,
    );
    let out = f
        .cmd()
        .env_remove("HERDER_SKILLS_DIR")
        .args(["dispatch", "--executor", "codex", "--repo", ".", "--json", "--brief"])
        .arg(f.root.join("brief.md"))
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let dispatch: Value = serde_json::from_slice(&out.stdout).unwrap();
    let id = dispatch["data"]["run_id"].as_str().unwrap();
    let dir = f.dir(id).canonicalize().unwrap();

    // Point HERDER_SKILLS_DIR at broken override scripts; --run-dir must stay strictly embedded.
    f.script("codex-implementer", "status_classic", "touch \"$HERDER_SKILLS_DIR/decoy-status-called\"; exit 1");
    f.script("codex-implementer", "resume_classic", "touch \"$HERDER_SKILLS_DIR/decoy-resume-called\"; exit 1");

    let waited = f
        .cmd()
        .args([
            "wait",
            "--run-dir",
            dir.to_str().unwrap(),
            "--soft-deadline",
            "1",
            "--wrap-up",
            "--wrap-up-grace",
            "10",
            "--timeout",
            "12",
            "--json",
        ])
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&waited.stdout);
    let stderr = String::from_utf8_lossy(&waited.stderr);
    assert!(waited.status.success(), "status={:?}\nstdout={stdout}\nstderr={stderr}", waited.status);
    let result: Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(result["data"]["runs"][0]["state"], "finished", "{result}");
    assert_eq!(f.record(id)["attempt"], 2);
    assert_eq!(fs::read_to_string(dir.join("final2.md")).unwrap(), "embedded wrap-up report\n");
    assert!(!f.skills.join("decoy-status-called").exists(), "status override script was invoked under --run-dir");
    assert!(!f.skills.join("decoy-resume-called").exists(), "resume override script was invoked under --run-dir");
}

#[test]
fn checked_codex_requires_the_latest_complete_turn_event_even_with_a_report() {
    for (events, checked_code, legacy_state) in [
        ("", 1, "finished"),
        (r#"printf '%s\n' '{"type":"turn.completed"}' '{"type":"turn.started"}'"#, 1, "finished"),
        (r#"printf '%s\n' '{"type":"turn.completed"}' '{"type":"turn.failed"}'"#, 1, "failed"),
        (
            r#"printf '%s\n' '{"type":"turn.started"}' '{"type":"turn.completed"}'; printf '%s' '{"type":"turn.failed"'"#,
            0,
            "finished",
        ),
    ] {
        let (f, skills) = setup();
        f.executable(
            &f.bin.join("codex"),
            &format!(
                r#"while [ "$1" != -o ]; do shift; done
echo 'stub report' > "$2"
printf '%s\n' '{{"type":"thread.started","thread_id":"stub-thread"}}'
{events}
sleep 0.05
exit {worker_code}"#,
                worker_code = if checked_code == 0 { 0 } else { 9 },
            ),
        );
        let (code, result) = call(
            &f,
            &skills,
            &[
                "dispatch",
                "--executor",
                "codex",
                "--repo",
                ".",
                "--brief",
                f.root.join("brief.md").to_str().unwrap(),
                "--check",
                "touch \"$HERDER_STATE_DIR/checked\"",
                "--check-timeout",
                "3",
            ],
        );
        assert_eq!(code, checked_code, "{result}");
        let id = result["data"]["run_id"].as_str().unwrap();
        let (_, status) = call(&f, &skills, &["status", id]);
        assert_eq!(status["data"]["observation"]["state"], legacy_state, "{status}");
        let verified = result["data"]["verification"]["verdict"] == "pass";
        assert_eq!(checked_code == 0, verified);
        assert_eq!(f.state.join("checked").exists(), verified);
        if checked_code != 0 && legacy_state == "finished" {
            assert!(result["data"]["verification"]["message"].as_str().unwrap().contains("turn.completed"));
        }
        assert_eq!(f.record(id)["verifications"].as_array().unwrap().len(), usize::from(verified));
    }
}

#[test]
fn embedded_codex_resume_worker_finds_its_own_pid_recorded_at_startup() {
    let (f, _) = setup();
    let home = f.root.join("home");
    fs::create_dir(&home).unwrap();
    f.executable(
        &f.bin.join("codex"),
        r#"while [ "$#" -gt 0 ]; do
    if [ "$1" = -o ]; then shift; out=$1; echo 'stub report' > "$out"; break; fi
    shift
done
dir=$(dirname "$out")
echo "$$ $(cat "$dir/run.pid")" > "$dir/pid-seen-$(basename "$out")"
echo '{"type":"thread.started","thread_id":"stub-thread"}'
echo '{"type":"turn.completed"}'"#,
    );
    // An old launcher wrote run.pid from the shell after forking; disable that write so the
    // test fails unless the worker side records the pid before the worker starts.
    f.write("no-shell-printf.sh", "printf() { :; }\n");
    let call = |args: &[&str], bash_env: bool| {
        let mut cmd = f.cmd();
        cmd.env_remove("HERDER_SKILLS_DIR").env("HOME", &home);
        if bash_env {
            cmd.env("BASH_ENV", f.root.join("no-shell-printf.sh"));
        }
        let out = cmd.args(args).arg("--json").output().unwrap();
        (out.status.code().unwrap(), serde_json::from_slice::<Value>(&out.stdout).unwrap())
    };
    let brief = f.root.join("brief.md");
    let (code, dispatch) = call(
        &["dispatch", "--executor", "codex", "--mode", "review", "--repo", ".", "--brief", brief.to_str().unwrap()],
        false,
    );
    assert_eq!(code, 0, "{dispatch}");
    let id = dispatch["data"]["run_id"].as_str().unwrap();
    let (code, resumed) = call(&["resume", id, "--brief", brief.to_str().unwrap()], true);
    assert_eq!(code, 0, "{resumed}");
    let seen = fs::read_to_string(f.dir(id).join("pid-seen-final2.md")).unwrap();
    let mut pids = seen.split_whitespace();
    let own = pids.next();
    assert_eq!(pids.next(), own, "the resumed worker started before its pid was recorded: {seen:?}");
    assert_eq!(f.record(id)["attempt"], 2, "{resumed}");
}

const AGY_MODEL: &str = "gemini-4-neon-high";
const AGY_SUCCESS: &str = include_str!("../fixtures/agy/review-success.jsonl");

#[test]
fn agy_report_materializes_after_worker_exit_while_a_child_survives() {
    let (f, _) = setup();
    let launch = f.dispatch("agy", &["--model", AGY_MODEL], 0);
    let id = launch["data"]["run_id"].as_str().unwrap();
    let dir = f.dir(id);
    let mut run = f.record(id);
    run["launch"]["intent"] = json!({
        "state": "stop_sent",
        "worker": {"pid": 43210, "lstart": "Sat Nov 28 16:00:01 2026"},
        "descendants": [{"pid": 4242, "lstart": "Sat Nov 28 16:00:02 2026"}],
    });
    fs::write(dir.join("run.json"), serde_json::to_vec(&run).unwrap()).unwrap();
    fs::write(dir.join("events.jsonl"), AGY_SUCCESS).unwrap();
    f.executable(
        &f.bin.join("ps"),
        r#"case "$1" in
-Ao) echo '4242 1 4242 S Sat Nov 28 16:00:02 2026';;
-p) echo 'unrelated process';;
*) exit 90;;
esac"#,
    );
    assert!(!dir.join("final.md").exists());
    let report = Fixture::call_with(f.cmd().env_remove("HERDER_SKILLS_DIR"), &["report", id], 0);
    let data = &report["data"];
    let result: Value = serde_json::from_str(AGY_SUCCESS.lines().last().unwrap()).unwrap();
    assert_eq!(data["report"]["content"], result["result"]["response"]);
    assert_eq!(data["observation"]["state"], "running", "{report}");
    assert!(data["observation"]["evidence"].as_str().unwrap().contains("1 child process still running: 4242"));
    assert_eq!(f.record(id)["launch"]["intent"]["state"], "stop_sent");
}

#[test]
fn stop_reaps_a_worker_command_in_its_own_process_group() {
    let (f, _) = setup();
    fs::remove_file(f.bin.join("kill")).unwrap();
    fs::write(
        stub_body(&f.bin.join("codex")),
        r#"#!/usr/bin/python3
import os
import signal
import subprocess
import sys
from pathlib import Path

signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
child = subprocess.Popen(["/bin/sleep", "60"], start_new_session=True)
Path(os.environ["HERDER_STATE_DIR"], "child-pid").write_text(str(child.pid))
print('{"type":"thread.started","thread_id":"stub-thread"}', flush=True)
signal.pause()
"#,
    )
    .unwrap();
    let brief = f.root.join("brief.md");
    let mut cmd = f.cmd();
    cmd.env_remove("HERDER_SKILLS_DIR");
    let launch = Fixture::call_with(
        &mut cmd,
        &["dispatch", "--executor", "codex", "--brief", brief.to_str().unwrap(), "--repo", "."],
        0,
    );
    let id = launch["data"]["run_id"].as_str().unwrap();
    let child: libc::pid_t = fs::read_to_string(f.state.join("child-pid")).unwrap().parse().unwrap();
    let stopped = f.cmd().env_remove("HERDER_SKILLS_DIR").args(["stop", id, "--json"]).output();
    // SAFETY: this positive PID belongs to the sleep the fixture just started.
    let exists = || unsafe { libc::kill(child, 0) == 0 };
    let deadline = Instant::now() + Duration::from_secs(1);
    while exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    let leaked = exists();
    if leaked {
        // SAFETY: clean up the fixture's sleep before asserting the regression.
        unsafe { libc::kill(child, libc::SIGKILL) };
    }
    let stopped = stopped.unwrap();
    assert!(stopped.status.success(), "{stopped:?}");
    let reply: Value = serde_json::from_slice(&stopped.stdout).unwrap();
    assert_eq!(reply["data"]["observation"]["state"], "stopped", "{reply}");
    assert!(!leaked, "worker's sleep {child} survived stop");
}

#[test]
fn agy_refuses_effort_extras_and_missing_model_before_recording() {
    let f = Fixture::new();
    for (args, message) in [
        (&["--model", AGY_MODEL, "--effort", "high"][..], "choose an effort in the --model slug"),
        (&["--mode", "review", "--model", AGY_MODEL, "--", "--mode", "accept-edits"], "extra arguments after --"),
        (&[], "agy requires --model"),
        (&["--model", ""], "agy requires --model"),
    ] {
        let result = f.dispatch("agy", args, 2);
        assert!(result["data"]["message"].as_str().unwrap().contains(message), "{result}");
        assert!(!f.state.join("runs").exists());
    }
}

#[test]
fn agy_resume_refuses_without_recording_an_attempt() {
    let f = Fixture::new();
    let launch = f.dispatch("agy", &["--model", AGY_MODEL], 0);
    let id = launch["data"]["run_id"].as_str().unwrap();
    f.status("exited", "COMPLETED");
    let record = f.record(id);
    let refused =
        f.call(&["resume", id, "--brief", f.root.join("brief.md").to_str().unwrap(), "--request-id", "agy-retry"], 1);
    assert!(refused["error"].as_str().unwrap().contains("agy does not support resume"));
    assert_eq!(f.record(id), record);
    assert!(!f.dir(id).join("input2.md").exists());
}

#[test]
fn agy_stop_requires_the_exact_log_marker() {
    let f = Fixture::new();
    let launch = f.dispatch("agy", &["--model", AGY_MODEL], 0);
    let id = launch["data"]["run_id"].as_str().unwrap();
    let log = f.dir(id).join("agy.log");
    fs::write(f.skills.join("ps"), format!("agy --log-file {}.other -p brief\n", log.display())).unwrap();
    let refused = f.call(&["stop", id], 1);
    assert!(refused["error"].as_str().unwrap().contains("refusing TERM"));
    assert!(!f.state.join("kill-args").exists());

    fs::write(f.skills.join("ps"), format!("agy --log-file {} -p brief\n", log.display())).unwrap();
    let stopped = f.call(&["stop", id], 0);
    assert_eq!(stopped["data"]["observation"]["state"], "stopped");
    assert_eq!(fs::read_to_string(f.state.join("kill-args")).unwrap(), "-TERM\n--\n-43210\n");
}

#[test]
fn agy_status_is_unknown_when_ps_fails() {
    let (f, _) = setup();
    let pid = std::process::id();
    f.script(
        "agy-review",
        "launch_agy",
        &format!(
            r#"echo {pid} > "$3/run.pid"
echo native-1 > "$3/conversation-id"
echo "RUN_DIR=$3 PID={pid} CONVERSATION_ID=native-1""#
        ),
    );
    let launch = f.dispatch("agy", &["--model", AGY_MODEL, "--goal", "release"], 0);
    let id = launch["data"]["run_id"].as_str().unwrap();
    let dir = f.dir(id);
    fs::write(dir.join("events.jsonl"), AGY_SUCCESS).unwrap();
    f.executable(&f.bin.join("ps"), "echo 'ps: permission denied' >&2\nexit 1");

    let status = || Fixture::call_with(f.cmd().env_remove("HERDER_SKILLS_DIR"), &["status", id], 0);
    let observed = status();
    let observation = &observed["data"]["observation"];
    assert_eq!(observation["state"], "unknown", "{observed}");
    assert_eq!(observation["cause"], "unrecognized_status");
    assert!(!dir.join("final.md").exists());

    let work =
        Fixture::call_with(f.cmd().env_remove("HERDER_SKILLS_DIR"), &["work", "show", "release", "--repo", "."], 0);
    assert_eq!(work["data"]["runs"][0]["id"], id);
    assert_eq!(work["data"]["runs"][0]["observation"], json!({"state":"unknown","cause":"query_failed"}));
    assert!(!dir.join("final.md").exists());

    f.executable(&f.bin.join("ps"), "echo unrelated-process");
    assert_eq!(status()["data"]["observation"]["state"], "finished");
    assert!(dir.join("final.md").exists());
}

#[test]
fn agy_doctor_accepts_a_host_without_api_key_settings() {
    let (f, _) = setup();
    let mut cmd = f.cmd();
    cmd.env_remove("HERDER_SKILLS_DIR").env_remove("GEMINI_API_KEY");
    let result = Fixture::call_with(&mut cmd, &["doctor", "--executor", "agy"], 0);
    let checks = result["data"]["executors"][0]["checks"].as_array().unwrap();
    assert!(checks.iter().any(|check| check["item"] == "agy" && check["ok"] == true));
}

#[test]
fn agy_status_interprets_captured_streams() {
    let f = Fixture::new();
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("vendor/ai-skills/agy-review/scripts/status_agy.sh");
    for (name, stream, verdict) in [
        ("review-success", AGY_SUCCESS, "COMPLETED"),
        ("denied", include_str!("../fixtures/agy/denied.jsonl"), "FAILED (denied actions: Bash)"),
        ("interrupted", include_str!("../fixtures/agy/interrupted.jsonl"), "STOPPED (interrupted)"),
        ("died", AGY_SUCCESS.lines().next().unwrap(), "DIED (no result event)"),
        (
            "error",
            r#"{"event":"result","result":{"status":"ERROR","error":"request failed"}}"#,
            "FAILED (request failed)",
        ),
        (
            "empty",
            r#"{"event":"result","result":{"status":"SUCCESS","denied_actions":[],"response":""}}"#,
            "FAILED (result status SUCCESS or empty response)",
        ),
    ] {
        let dir = f.root.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("events.jsonl"), stream).unwrap();
        if name == "denied" {
            fs::write(dir.join("stderr.log"), include_str!("../fixtures/agy/denied.stderr")).unwrap();
        }
        let out = Command::new("bash").arg(&script).arg(&dir).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert!(String::from_utf8(out.stdout).unwrap().contains(&format!("verdict: {verdict}\n")));
        let report = dir.join("final.md");
        if name == "review-success" {
            let result: Value = serde_json::from_str(stream.lines().last().unwrap()).unwrap();
            assert_eq!(fs::read_to_string(report).unwrap(), result["result"]["response"].as_str().unwrap());
            let init: Value = serde_json::from_str(stream.lines().next().unwrap()).unwrap();
            assert_eq!(fs::read_to_string(dir.join("conversation-id")).unwrap().trim(), init["conversation_id"]);
        } else {
            assert!(!report.exists());
        }
    }
}

#[test]
fn embedded_agy_dispatch_uses_the_review_and_direct_contracts() {
    for mode in ["review", "direct"] {
        let (f, _) = setup();
        f.write("agy-events.jsonl", AGY_SUCCESS);
        f.executable(
            &f.bin.join("agy"),
            r#"if IFS= read -r ignored; then exit 90; fi
pwd > "$HERDER_STATE_DIR/agy-cwd"
printf '%s\0' "$@" > "$HERDER_STATE_DIR/agy-args"
if [ "$7" = --mode ]; then touch unexpected.txt; fi
cat "$HERDER_STATE_DIR/../agy-events.jsonl""#,
        );
        let mut cmd = f.cmd();
        cmd.env_remove("HERDER_SKILLS_DIR").env_remove("GEMINI_API_KEY");
        let brief = f.root.join("brief.md");
        let mut args = vec![
            "dispatch",
            "--executor",
            "agy",
            "--mode",
            mode,
            "--model",
            AGY_MODEL,
            "--repo",
            ".",
            "--brief",
            brief.to_str().unwrap(),
        ];
        if mode == "review" {
            args.extend(["--check", "true"]);
        }
        let launch = Fixture::call_with(&mut cmd, &args, i32::from(mode == "review"));
        let id = launch["data"]["run_id"].as_str().unwrap();
        let dir = f.dir(id);
        let log = dir.join("agy.log");
        let input = fs::read_to_string(&brief).unwrap();
        let mut expected_args =
            vec!["--log-file", log.to_str().unwrap(), "--model", AGY_MODEL, "--output-format", "stream-json"];
        if mode == "review" {
            expected_args.extend(["--mode", "plan"]);
            assert!(launch["data"]["verification"]["scope"]["output"].as_str().unwrap().contains("unexpected.txt"));
        }
        expected_args.extend(["--dangerously-skip-permissions", "-p", &input, ""]);
        assert_eq!(fs::read(f.state.join("agy-args")).unwrap(), expected_args.join("\0").as_bytes());
        assert_eq!(fs::read_to_string(f.state.join("agy-cwd")).unwrap().trim(), f.repo.to_str().unwrap());
        let native = &f.record(id)["launch"]["native"];
        assert_eq!(native["executor"], "agy");
        let init: Value = serde_json::from_str(AGY_SUCCESS.lines().next().unwrap()).unwrap();
        assert_eq!(native["conversation_id"], init["conversation_id"]);
        let call = |args: &[&str], code| Fixture::call_with(f.cmd().env_remove("HERDER_SKILLS_DIR"), args, code);
        call(&["wait", "--run-dir", dir.to_str().unwrap()], 0);
        assert_eq!(call(&["status", id], 0)["data"]["observation"]["state"], "finished");
        assert_eq!(call(&["ls"], 0)["data"]["summary"]["agy"]["finished"], 1);
        let result: Value = serde_json::from_str(AGY_SUCCESS.lines().last().unwrap()).unwrap();
        assert_eq!(call(&["report", id], 0)["data"]["report"]["content"], result["result"]["response"]);
        if mode == "direct" {
            f.write_repo("src/worker.rs", "worker edit");
            call(&["verify", id, "--path", "src/"], 0);
        }
    }
}

#[test]
fn agy_falls_back_to_embedded_scripts_when_omitted_from_skills_dir() {
    let (f, _) = setup();
    fs::remove_dir_all(f.skills.join("agy-review")).unwrap();
    f.write("agy-events.jsonl", AGY_SUCCESS);
    f.executable(&f.bin.join("agy"), r#"cat "$HERDER_STATE_DIR/../agy-events.jsonl""#);

    let doctor = f.call(&["doctor"], 0);
    let agy_checks = doctor["data"]["executors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["executor"] == "agy")
        .unwrap()["checks"]
        .as_array()
        .unwrap();
    for script in ["agy-review/scripts/launch_agy.sh", "agy-review/scripts/status_agy.sh"] {
        let expected = format!("{script} (embedded fallback)");
        assert!(agy_checks.iter().any(|check| check["item"] == expected && check["ok"] == true), "{agy_checks:?}");
    }

    let brief = f.root.join("brief.md");
    let launch = f.call(
        &[
            "dispatch",
            "--executor",
            "agy",
            "--mode",
            "review",
            "--model",
            AGY_MODEL,
            "--repo",
            ".",
            "--brief",
            brief.to_str().unwrap(),
        ],
        0,
    );
    let id = launch["data"]["run_id"].as_str().unwrap();
    assert_eq!(f.call(&["status", id], 0)["data"]["observation"]["state"], "finished");
    let result: Value = serde_json::from_str(AGY_SUCCESS.lines().last().unwrap()).unwrap();
    assert_eq!(f.call(&["report", id], 0)["data"]["report"]["content"], result["result"]["response"]);

    // Non-agy scripts have no fallback when missing from HERDER_SKILLS_DIR.
    fs::remove_file(f.skills.join("vibe-implementer/scripts/launch_vibe.sh")).unwrap();
    let failed = f.call(&["doctor", "--executor", "vibe"], 1);
    let vibe_checks = failed["data"]["executors"][0]["checks"].as_array().unwrap();
    assert!(
        vibe_checks
            .iter()
            .any(|check| check["item"].as_str().unwrap().ends_with("launch_vibe.sh") && check["ok"] == false),
        "{vibe_checks:?}"
    );
}

#[test]
fn embedded_vibe_and_codex_scripts_enforce_runtime_hygiene_and_defaults() {
    let (f, _) = setup();
    let home = f.root.join("empty-home");
    fs::create_dir(&home).unwrap();
    fs::write(
        stub_body(&f.bin.join("vibe")),
        r#"#!/usr/bin/python3
import json, os, pathlib, sys
args = sys.argv
out = pathlib.Path(args[args.index('--output-dir') + 1])
out.mkdir()
pathlib.Path(os.environ['HERDER_STATE_DIR'], 'vibe-args').write_text('\n'.join(args))
pathlib.Path(os.environ['HERDER_STATE_DIR'], 'vibe-env').write_text(json.dumps({
    'save_dir': os.environ.get('VIBE_SESSION_LOGGING__SAVE_DIR'),
    'no_bytecode': os.environ.get('PYTHONDONTWRITEBYTECODE'),
}))
(out / 'export.json').write_text(json.dumps({
    'outcome': 'finished',
    'config': {'active_model': 'stub', 'models': {'stub': {'name': 'stub', 'thinking': 'low'}}},
}))
print('{"sessionId":"stub-session"}')
print('{"type":"message","role":"assistant","content":[{"type":"text","text":"Blocked: waiting on spec"}]}')
"#,
    )
    .unwrap();
    let brief = f.root.join("brief.md");
    let call_embedded = |args: &[&str]| {
        let mut cmd = f.cmd();
        cmd.env_remove("HERDER_SKILLS_DIR")
            .env_remove("VIBE_SESSION_LOGGING__SAVE_DIR")
            .env_remove("PYTHONDONTWRITEBYTECODE")
            .env("HOME", &home);
        Fixture::call_with(&mut cmd, args, 0)
    };
    let dispatch = call_embedded(&[
        "dispatch",
        "--executor",
        "vibe",
        "--mode",
        "review",
        "--repo",
        ".",
        "--brief",
        brief.to_str().unwrap(),
        "--",
        "--thinking",
        "low",
    ]);
    let id = dispatch["data"]["run_id"].as_str().unwrap();
    let vibe_args = fs::read_to_string(f.state.join("vibe-args")).unwrap();
    assert!(vibe_args.lines().any(|arg| arg == "--trust"), "{vibe_args}");
    let vibe_env: Value = serde_json::from_str(&fs::read_to_string(f.state.join("vibe-env")).unwrap()).unwrap();
    assert_eq!(vibe_env["save_dir"], json!(f.state.join("vibe-sessions")));
    assert_eq!(vibe_env["no_bytecode"], "1");
    assert_eq!(fs::read_to_string(f.dir(id).join("requested-thinking")).unwrap().trim(), "low");

    let status = call_embedded(&["status", id]);
    assert_eq!(status["data"]["observation"]["state"], "finished");
    let evidence = status["data"]["observation"]["evidence"].as_str().unwrap();
    assert!(evidence.contains("semantic_block: true"), "{evidence}");
    assert!(!evidence.contains("ROUTE MISMATCH"), "{evidence}");

    // Embedded Codex launch & resume default to approval_policy="never" and PYTHONDONTWRITEBYTECODE=1.
    fs::write(
        stub_body(&f.bin.join("codex")),
        r#"#!/usr/bin/python3
import os, pathlib, sys
args = sys.argv
pathlib.Path(os.environ['HERDER_STATE_DIR'], 'codex-args').write_text('\n'.join(args))
pathlib.Path(os.environ['HERDER_STATE_DIR'], 'codex-bytecode').write_text(os.environ.get('PYTHONDONTWRITEBYTECODE', ''))
pathlib.Path(args[args.index('-o') + 1]).write_text('stub report')
print('{"type":"thread.started","thread_id":"stub-thread"}')
print('{"type":"turn.completed"}')
"#,
    )
    .unwrap();
    let dispatch = call_embedded(&[
        "dispatch",
        "--executor",
        "codex",
        "--mode",
        "direct",
        "--repo",
        ".",
        "--brief",
        brief.to_str().unwrap(),
    ]);
    let codex_id = dispatch["data"]["run_id"].as_str().unwrap();
    let codex_args = fs::read_to_string(f.state.join("codex-args")).unwrap();
    assert!(codex_args.contains("-c\napproval_policy=\"never\"\n"), "{codex_args}");
    assert_eq!(fs::read_to_string(f.state.join("codex-bytecode")).unwrap(), "1");
    call_embedded(&["resume", codex_id, "--brief", brief.to_str().unwrap()]);
    let resume_args = fs::read_to_string(f.state.join("codex-args")).unwrap();
    assert!(resume_args.contains("-c\napproval_policy=\"never\"\n"), "{resume_args}");
    assert_eq!(fs::read_to_string(f.state.join("codex-bytecode")).unwrap(), "1");
}

fn isolation_config(f: &Fixture, value: Value) -> PathBuf {
    let path = f.root.join("agent-report-config.json");
    fs::write(&path, value.to_string()).unwrap();
    path
}

fn dispatch_with_config(f: &Fixture, cmd: &mut Command, extra: &[&str], expected: i32) -> Value {
    let brief = f.root.join("brief.md");
    let mut args = vec!["dispatch", "--brief", brief.to_str().unwrap(), "--repo", "."];
    args.extend(extra);
    Fixture::call_with(cmd, &args, expected)
}

/// Provider and transport switches a pinned launch neutralizes; kept independent of
/// NEUTRALIZED_ENV in src/claude.rs and of the recording list in the claude stub.
const NEUTRALIZED_ENV: &[&str] = &[
    "CLAUDE_CODE_USE_BEDROCK",
    "CLAUDE_CODE_USE_VERTEX",
    "CLAUDE_CODE_USE_FOUNDRY",
    "CLAUDE_CODE_USE_ANTHROPIC_AWS",
    "CLAUDE_CODE_USE_ANTHROPIC_GOOGLE_CLOUD",
    "CLAUDE_CODE_USE_MANTLE",
    "CLAUDE_CODE_USE_GATEWAY",
    "ANTHROPIC_UNIX_SOCKET",
    "CLAUDE_CODE_PROVIDER_MANAGED_BY_HOST",
];

/// An isolated checkout whose config lists `https://gateway.example.test`.
fn isolated_claude_fixture() -> (Fixture, PathBuf) {
    let f = Fixture::new();
    f.git(&["remote", "add", "origin", "git@github.com:acme/x.git"]);
    let config = isolation_config(
        &f,
        json!({"localRemotes": ["github.com/acme/"], "claudeGateways": ["https://gateway.example.test"]}),
    );
    (f, config)
}

/// The `--settings` JSON the claude stub validated and saved on its last `--bg`
/// launch; the stub counts the options at real argument boundaries.
fn claude_settings(f: &Fixture) -> Value {
    serde_json::from_slice(&fs::read(f.state.join("claude-settings")).unwrap()).unwrap()
}

/// The claude stub's recorded environment on its last `--bg` launch: name to value,
/// or None when the name was unset.
fn claude_env(f: &Fixture) -> BTreeMap<String, Option<String>> {
    fs::read_to_string(f.state.join("claude-env"))
        .unwrap()
        .lines()
        .map(|line| match line.split_once('=') {
            Some((name, value)) => (name.to_owned(), Some(value.to_owned())),
            None => (line.to_owned(), None),
        })
        .collect()
}

/// The frozen refusal a claude arm gets on an isolated checkout, with no side effects.
fn assert_claude_isolated_refused(f: &Fixture, label: &str, refused: Value) {
    assert_eq!(
        refused["data"],
        json!({"outcome": "isolated_repo", "executor": "claude", "matched": "github.com/acme"}),
        "{label}: {refused}"
    );
    assert!(!f.state.join("runs").exists(), "{label}");
    assert!(!f.state.join("claude-args").exists(), "{label}");
}

#[test]
fn dispatch_refuses_agy_on_an_isolated_remote() {
    let f = Fixture::new();
    f.git(&["remote", "add", "origin", "git@github.com:acme/x.git"]);
    let config = isolation_config(&f, json!({"localRemotes": ["github.com/acme/"] }));
    let mut cmd = f.cmd();
    cmd.env("REPORT_CONFIG", &config);
    let refused = dispatch_with_config(&f, &mut cmd, &["--executor", "agy", "--model", AGY_MODEL], 1);
    assert_eq!(refused["data"], json!({"outcome": "isolated_repo", "executor": "agy", "matched": "github.com/acme"}));
    assert!(!f.state.join("runs").exists());

    // Inherited GIT_DIR from an enclosing hook pointing at another repo cannot bypass remote matching.
    let other = Fixture::new();
    other.git(&["remote", "add", "origin", "git@github.com:octocat/herder.git"]);
    let mut cmd = f.cmd();
    cmd.env("REPORT_CONFIG", &config).env("GIT_DIR", other.repo.join(".git"));
    let refused = dispatch_with_config(&f, &mut cmd, &["--executor", "agy", "--model", AGY_MODEL], 1);
    assert_eq!(refused["data"]["outcome"], "isolated_repo");
    assert!(!f.state.join("runs").exists());
}

#[test]
fn dispatch_refuses_agy_on_an_isolated_path() {
    let f = Fixture::new();
    let root = f.root.to_str().unwrap().to_owned();
    let config = isolation_config(&f, json!({"localPaths": [root] }));
    let mut cmd = f.cmd();
    cmd.env("REPORT_CONFIG", &config);
    let refused = dispatch_with_config(&f, &mut cmd, &["--executor", "agy", "--model", AGY_MODEL], 1);
    assert_eq!(refused["data"]["outcome"], "isolated_repo");
    assert_eq!(refused["data"]["matched"], json!(root));
    assert!(!f.state.join("runs").exists());
}

#[test]
fn dispatch_allows_vibe_and_unlisted_remotes_under_an_isolation_config() {
    let f = Fixture::new();
    f.git(&["remote", "add", "origin", "git@github.com:acme/x.git"]);
    let config = isolation_config(&f, json!({"localRemotes": ["github.com/acme/"] }));
    // vibe and codex arms on an isolated checkout are never refused by this guard.
    for executor in ["vibe", "codex"] {
        let mut cmd = f.cmd();
        cmd.env("REPORT_CONFIG", &config);
        let launched = dispatch_with_config(&f, &mut cmd, &["--executor", executor], 0);
        assert!(launched["data"]["run_id"].as_str().is_some(), "{executor}: {launched}");
    }

    let g = Fixture::new();
    g.git(&["remote", "add", "origin", "git@github.com:octocat/herder.git"]);
    let config = isolation_config(&g, json!({"localRemotes": ["github.com/acme/"] }));
    let mut cmd = g.cmd();
    cmd.env("REPORT_CONFIG", &config);
    let launched = dispatch_with_config(&g, &mut cmd, &["--executor", "agy", "--model", AGY_MODEL], 0);
    assert!(launched["data"]["run_id"].as_str().is_some(), "{launched}");

    // A local-only repo with no configured remotes is allowed under a localRemotes config.
    let h = Fixture::new();
    let config = isolation_config(&h, json!({"localRemotes": ["github.com/acme/"] }));
    let mut cmd = h.cmd();
    cmd.env("REPORT_CONFIG", &config);
    let launched = dispatch_with_config(&h, &mut cmd, &["--executor", "agy", "--model", AGY_MODEL], 0);
    assert!(launched["data"]["run_id"].as_str().is_some(), "{launched}");
}

#[test]
fn dispatch_refuses_claude_on_an_isolated_repo_without_a_listed_designated_gateway() {
    // One fixture for the whole table: every row refuses before any side effect.
    let (f, config) = isolated_claude_fixture();
    let profile = f.root.join("claude-profile");
    for (label, env_url, settings) in [
        ("unlisted env URL", Some("https://other.example.test"), None),
        (
            "unlisted env URL with a listed profile",
            Some("https://other.example.test"),
            Some(r#"{"env":{"ANTHROPIC_BASE_URL":"https://gateway.example.test"}}"#),
        ),
        ("double trailing slash env URL", Some("https://gateway.example.test//"), None),
        (
            "empty env with listed settings",
            Some(""),
            Some(r#"{"env":{"ANTHROPIC_BASE_URL":"https://gateway.example.test"}}"#),
        ),
        ("whitespace env URL", Some("   "), None),
        ("no gateway at all", None, None),
        ("unlisted settings URL", None, Some(r#"{"env":{"ANTHROPIC_BASE_URL":"https://other.example.test"}}"#)),
        ("empty settings URL", None, Some(r#"{"env":{"ANTHROPIC_BASE_URL":""}}"#)),
        ("non-string settings URL", None, Some(r#"{"env":{"ANTHROPIC_BASE_URL":true}}"#)),
        ("unparseable settings", None, Some("not json")),
    ] {
        let mut cmd = f.cmd();
        cmd.env("REPORT_CONFIG", &config);
        if let Some(url) = env_url {
            cmd.env("ANTHROPIC_BASE_URL", url);
        }
        let mut args = vec!["--executor", "claude"];
        if let Some(body) = settings {
            fs::create_dir_all(&profile).unwrap();
            fs::write(profile.join("settings.json"), body).unwrap();
            args.extend(["--profile", profile.to_str().unwrap()]);
        }
        let refused = dispatch_with_config(&f, &mut cmd, &args, 1);
        assert_claude_isolated_refused(&f, label, refused);
    }

    // A non-UTF-8 env value is set, not unset: even with a profile settings.json
    // listing the gateway it refuses, so a regression treating it as unset would
    // fall back to the listed profile gateway, be admitted, and fail here.
    fs::create_dir_all(&profile).unwrap();
    fs::write(profile.join("settings.json"), r#"{"env":{"ANTHROPIC_BASE_URL":"https://gateway.example.test"}}"#)
        .unwrap();
    let mut cmd = f.cmd();
    cmd.env("REPORT_CONFIG", &config);
    cmd.env("ANTHROPIC_BASE_URL", std::ffi::OsStr::from_bytes(b"https://gateway.example.test/\xff"));
    let refused =
        dispatch_with_config(&f, &mut cmd, &["--executor", "claude", "--profile", profile.to_str().unwrap()], 1);
    assert_claude_isolated_refused(&f, "non-UTF-8 env URL", refused);

    // A config without the claudeGateways key admits nothing, even with a set shell URL.
    isolation_config(&f, json!({"localRemotes": ["github.com/acme/"] }));
    let mut cmd = f.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let refused = dispatch_with_config(&f, &mut cmd, &["--executor", "claude"], 1);
    assert_claude_isolated_refused(&f, "no claudeGateways key", refused);
}

#[test]
fn dispatch_pins_the_listed_gateway_into_a_mixed_matrix_launch() {
    let f = Fixture::new();
    f.git(&["remote", "add", "origin", "git@github.com:acme/x.git"]);
    // The listed entry is padded with whitespace and a trailing slash, second in the
    // list: admission must normalize the listed side, not just the designated value.
    let config = isolation_config(
        &f,
        json!({"localRemotes": ["github.com/acme/"], "claudeGateways": ["https://other.example.test", " https://gateway.example.test/ "]}),
    );
    let mut cmd = f.cmd();
    // A trailing slash normalizes away, and parent switches are neutralized at
    // launch rather than refused at admission.
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test/");
    for name in NEUTRALIZED_ENV {
        cmd.env(name, "1");
    }
    let launched = dispatch_with_config(
        &f,
        &mut cmd,
        &["--mode", "review", "--arm", "vibe:model-x", "--arm", "claude:model-y"],
        0,
    );
    let runs = launched["data"]["runs"].as_array().unwrap();
    assert_eq!(runs.len(), 2, "{launched}");
    let vibe_id = runs[0]["run_id"].as_str().unwrap();
    let claude_id = runs[1]["run_id"].as_str().unwrap();
    assert_eq!(f.record(vibe_id)["launch"]["native"]["executor"], json!("vibe"));
    assert_eq!(f.record(claude_id)["launch"]["native"]["executor"], json!("claude"));

    // The admission decision is recorded with the claude run only, normalized like
    // the comparison; the vibe run carries no pin.
    assert_eq!(f.record(claude_id)["claude_gateway"], json!("https://gateway.example.test"));
    assert!(f.record(vibe_id).get("claude_gateway").is_none(), "{}", f.record(vibe_id));

    // argv: herder's --settings gains the pinned env (the stub already enforces the
    // worktree and hook keys, so only the env is asserted here).
    let settings = claude_settings(&f);
    assert_eq!(settings["env"]["ANTHROPIC_BASE_URL"], json!("https://gateway.example.test"));
    for name in NEUTRALIZED_ENV {
        assert_eq!(settings["env"][*name], json!(""), "{name}: {settings}");
    }

    // Child env: the nine names are dropped even though the parent set them.
    let child = claude_env(&f);
    for name in NEUTRALIZED_ENV {
        assert_eq!(child.get(*name), Some(&None), "{name}: {child:?}");
    }
    assert_eq!(child.get("ANTHROPIC_BASE_URL"), Some(&Some("https://gateway.example.test".to_owned())), "{child:?}");
}

#[test]
fn dispatch_designates_the_gateway_from_the_env_then_the_profile_settings() {
    // One fixture for every designation source; each row rewrites the profile.
    let (f, config) = isolated_claude_fixture();
    let profile = f.root.join("claude-profile");
    fs::create_dir(&profile).unwrap();
    let dispatch = |env_url: Option<&str>, body: &str, via_env: bool| -> String {
        fs::write(profile.join("settings.json"), body).unwrap();
        let mut cmd = f.cmd();
        cmd.env("REPORT_CONFIG", &config);
        if let Some(url) = env_url {
            cmd.env("ANTHROPIC_BASE_URL", url);
        }
        let mut args = vec!["--executor", "claude"];
        if via_env {
            cmd.env("CLAUDE_CONFIG_DIR", &profile);
        } else {
            args.extend(["--profile", profile.to_str().unwrap()]);
        }
        let launched = dispatch_with_config(&f, &mut cmd, &args, 0);
        launched["data"]["run_id"].as_str().unwrap().to_owned()
    };

    // Env unset: the profile settings' string is designated and pinned.
    let run_id = dispatch(None, r#"{"env":{"ANTHROPIC_BASE_URL":"https://gateway.example.test/"}}"#, false);
    assert_eq!(f.record(&run_id)["claude_gateway"], json!("https://gateway.example.test"));
    assert_eq!(claude_settings(&f)["env"]["ANTHROPIC_BASE_URL"], json!("https://gateway.example.test"));

    // Env set: the profile settings are not consulted, even when they disagree.
    let run_id = dispatch(
        Some("https://gateway.example.test"),
        r#"{"env":{"ANTHROPIC_BASE_URL":"https://other.example.test"}}"#,
        false,
    );
    assert_eq!(f.record(&run_id)["claude_gateway"], json!("https://gateway.example.test"));

    // Env set: an unparseable profile settings.json still yields the env designation.
    let run_id = dispatch(Some("https://gateway.example.test"), "not json", false);
    assert_eq!(f.record(&run_id)["claude_gateway"], json!("https://gateway.example.test"));

    // CLAUDE_CONFIG_DIR designates that profile's settings when --profile is absent.
    let run_id = dispatch(None, r#"{"env":{"ANTHROPIC_BASE_URL":"https://gateway.example.test"}}"#, true);
    assert_eq!(f.record(&run_id)["claude_gateway"], json!("https://gateway.example.test"));
    assert_eq!(fs::read_to_string(f.state.join("profile")).unwrap(), format!("{}\n", profile.display()));
}

#[test]
fn isolated_claude_arms_refuse_native_extra_arguments() {
    // Dispatch with native extras is refused before anything is staged.
    let (f, config) = isolated_claude_fixture();
    let mut cmd = f.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let refused = dispatch_with_config(
        &f,
        &mut cmd,
        &["--executor", "claude", "--", "--settings", r#"{"env":{"ANTHROPIC_BASE_URL":"https://other.example.test"}}"#],
        1,
    );
    assert_claude_isolated_refused(&f, "dispatch extras", refused);

    // Handoff with native extras is refused the same way.
    let (g, config) = isolated_claude_fixture();
    let mut cmd = g.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let brief = g.root.join("brief.md");
    let refused = Fixture::call_with(
        &mut cmd,
        &["handoff", "--executor", "claude", "--brief", brief.to_str().unwrap(), "--repo", ".", "--", "--verbose"],
        1,
    );
    assert_claude_isolated_refused(&g, "handoff extras", refused);

    // A matrix carrying a claude arm with extras launches no arm.
    let (m, config) = isolated_claude_fixture();
    let mut cmd = m.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let refused = dispatch_with_config(
        &m,
        &mut cmd,
        &["--mode", "review", "--arm", "vibe:model-x", "--arm", "claude:model-y", "--", "--verbose"],
        1,
    );
    assert_claude_isolated_refused(&m, "matrix extras", refused);
    assert!(!m.state.join("launch-args").exists());

    // Resume refuses a run whose recorded extra is non-empty, even with a listed pin.
    let (r, config) = isolated_claude_fixture();
    let mut cmd = r.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let launched = dispatch_with_config(&r, &mut cmd, &["--executor", "claude"], 0);
    let run_id = launched["data"]["run_id"].as_str().unwrap();
    let run_json = r.dir(run_id).join("run.json");
    let mut record: Value = serde_json::from_slice(&fs::read(&run_json).unwrap()).unwrap();
    record["extra"] = json!(["--verbose"]);
    fs::write(&run_json, record.to_string()).unwrap();
    let before = r.record(run_id);
    let delta = r.root.join("delta.md");
    fs::write(&delta, "follow up\n").unwrap();
    let mut cmd = r.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let refused = Fixture::call_with(&mut cmd, &["resume", run_id, "--brief", delta.to_str().unwrap()], 1);
    assert_eq!(refused["data"]["outcome"], json!("isolated_repo"), "{refused}");
    assert_eq!(r.record(run_id), before);
    assert!(!r.dir(run_id).join("input2.md").exists());

    // The same extras on a checkout the config does not isolate launch unchanged:
    // master's argv (no env in --settings) and an inherited environment.
    let n = Fixture::new();
    n.git(&["remote", "add", "origin", "git@github.com:octocat/herder.git"]);
    let config = isolation_config(
        &n,
        json!({"localRemotes": ["github.com/acme/"], "claudeGateways": ["https://gateway.example.test"]}),
    );
    let mut cmd = n.cmd();
    // Clear the nine recorded names so ambient values cannot leak into the recording.
    for name in NEUTRALIZED_ENV {
        cmd.env_remove(name);
    }
    cmd.env("REPORT_CONFIG", &config)
        .env("ANTHROPIC_BASE_URL", "https://unlisted.example.test")
        .env("CLAUDE_CODE_USE_BEDROCK", "1");
    let launched = dispatch_with_config(&n, &mut cmd, &["--executor", "claude", "--", "--verbose"], 0);
    assert!(launched["data"]["run_id"].as_str().is_some(), "{launched}");
    let args = fs::read_to_string(n.state.join("claude-args")).unwrap();
    assert!(args.contains("--verbose\n"), "{args}");
    let settings = claude_settings(&n);
    assert!(settings.get("env").is_none(), "{settings}");
    let child = claude_env(&n);
    assert_eq!(child.get("ANTHROPIC_BASE_URL"), Some(&Some("https://unlisted.example.test".to_owned())), "{child:?}");
    assert_eq!(child.get("CLAUDE_CODE_USE_BEDROCK"), Some(&Some("1".to_owned())), "{child:?}");
}

#[test]
fn isolated_claude_refusal_messages_name_the_cause() {
    // Dispatch with native extras: the remedy is about extras, not gateways.
    let (f, config) = isolated_claude_fixture();
    let mut cmd = f.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let out = cmd
        .arg("dispatch")
        .args([
            "--executor",
            "claude",
            "--brief",
            f.root.join("brief.md").to_str().unwrap(),
            "--repo",
            ".",
            "--",
            "--verbose",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("native extra arguments"), "{stderr}");
    assert!(!stderr.contains("claudeGateways"), "{stderr}");
}

#[test]
fn isolated_refusals_precede_any_claude_settings_read() {
    // A FIFO at the default profile's settings.json blocks any reader forever, so a
    // prompt refusal proves designation never opened the file.
    let (f, config) = isolated_claude_fixture();
    let settings = f.root.join("fixture-home/.claude/settings.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    assert!(Command::new("mkfifo").arg(&settings).status().unwrap().success());
    for (label, extra) in [
        ("agy-only plan", &["--executor", "agy", "--model", AGY_MODEL][..]),
        ("claude arm with extras", &["--executor", "claude", "--", "--verbose"][..]),
    ] {
        let mut cmd = f.cmd();
        cmd.env("REPORT_CONFIG", &config);
        let brief = f.root.join("brief.md");
        let mut args = vec!["dispatch", "--brief", brief.to_str().unwrap(), "--repo", "."];
        args.extend(extra);
        let mut child = cmd
            .arg("--json")
            .args(&args)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        let finished = child.try_wait().unwrap().is_some();
        if !finished {
            let _ = child.kill();
        }
        let output = child.wait_with_output().unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(finished, "{label}: dispatch blocked reading the profile settings; {stderr}");
        assert_eq!(output.status.code(), Some(1), "{label}: {stderr}");
        let result: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(result["data"]["outcome"], json!("isolated_repo"), "{label}: {result}");
        assert!(!f.state.join("runs").exists(), "{label}");
    }
}

#[test]
fn resume_requires_a_recorded_pin_that_is_still_listed() {
    // A recorded pin that is still listed resumes with no launch flags and the
    // scrubbed child env, even when the shell now points at an unlisted URL.
    let (f, config) = isolated_claude_fixture();
    let mut cmd = f.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let launched = dispatch_with_config(&f, &mut cmd, &["--executor", "claude"], 0);
    let run_id = launched["data"]["run_id"].as_str().unwrap();
    f.agents("idle", "done", "native-session");
    fs::write(f.state.join("resume-repo"), f.repo.to_str().unwrap()).unwrap();
    fs::write(f.dir(run_id).join("final.md"), "earlier evidence").unwrap();
    let delta = f.root.join("delta.md");
    fs::write(&delta, "follow up\n").unwrap();
    let mut cmd = f.cmd();
    cmd.env("REPORT_CONFIG", &config)
        .env("ANTHROPIC_BASE_URL", "https://other.example.test")
        .env("CLAUDE_CODE_USE_BEDROCK", "1");
    Fixture::call_with(&mut cmd, &["resume", run_id, "--brief", delta.to_str().unwrap()], 0);
    assert_eq!(f.record(run_id)["attempt"], json!(2));
    // No launch flags on resume: exactly --bg --resume <session> <prompt>.
    assert_eq!(
        fs::read_to_string(f.state.join("resume-args")).unwrap(),
        "--bg\n--resume\nnative-session\nfollow up\n\n\nYour last reply is your final report.\n\n"
    );
    // The child env carries the recorded pin, not the shell's current URL or switches.
    let child = claude_env(&f);
    assert_eq!(child.get("ANTHROPIC_BASE_URL"), Some(&Some("https://gateway.example.test".to_owned())), "{child:?}");
    assert_eq!(child.get("CLAUDE_CODE_USE_BEDROCK"), Some(&None), "{child:?}");

    // A recorded pin that is no longer listed is refused; attempt and inputs unchanged.
    // The session is fully resumable, so only the pin check stands in the way.
    let (g, config) = isolated_claude_fixture();
    let mut cmd = g.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let launched = dispatch_with_config(&g, &mut cmd, &["--executor", "claude"], 0);
    let run_id = launched["data"]["run_id"].as_str().unwrap();
    let before = g.record(run_id);
    g.agents("idle", "done", "native-session");
    fs::write(g.state.join("resume-repo"), g.repo.to_str().unwrap()).unwrap();
    fs::write(g.dir(run_id).join("final.md"), "earlier evidence").unwrap();
    isolation_config(
        &g,
        json!({"localRemotes": ["github.com/acme/"], "claudeGateways": ["https://other.example.test"]}),
    );
    let delta = g.root.join("delta.md");
    fs::write(&delta, "follow up\n").unwrap();
    let mut cmd = g.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let refused = Fixture::call_with(&mut cmd, &["resume", run_id, "--brief", delta.to_str().unwrap()], 1);
    assert_eq!(refused["data"]["outcome"], json!("isolated_repo"), "{refused}");
    assert_eq!(g.record(run_id), before);
    assert!(!g.dir(run_id).join("input2.md").exists());

    // A run launched without a recorded pin is refused on an isolated checkout,
    // even when the shell currently names a listed gateway. The session is fully
    // resumable, so only the missing pin stands in the way.
    let h = Fixture::new();
    h.git(&["remote", "add", "origin", "git@github.com:acme/x.git"]);
    let mut cmd = h.cmd();
    cmd.env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let launched = dispatch_with_config(&h, &mut cmd, &["--executor", "claude"], 0);
    let run_id = launched["data"]["run_id"].as_str().unwrap();
    assert!(h.record(run_id).get("claude_gateway").is_none());
    let before = h.record(run_id);
    h.agents("idle", "done", "native-session");
    fs::write(h.state.join("resume-repo"), h.repo.to_str().unwrap()).unwrap();
    fs::write(h.dir(run_id).join("final.md"), "earlier evidence").unwrap();
    let config = isolation_config(
        &h,
        json!({"localRemotes": ["github.com/acme/"], "claudeGateways": ["https://gateway.example.test"]}),
    );
    let delta = h.root.join("delta.md");
    fs::write(&delta, "follow up\n").unwrap();
    let mut cmd = h.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let refused = Fixture::call_with(&mut cmd, &["resume", run_id, "--brief", delta.to_str().unwrap()], 1);
    assert_eq!(refused["data"]["outcome"], json!("isolated_repo"), "{refused}");
    assert_eq!(h.record(run_id), before);
    assert!(!h.dir(run_id).join("input2.md").exists());

    // The human remedy for a missing pin is a fresh dispatch, not a listing change.
    let mut cmd = h.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let out = cmd.arg("resume").args([run_id, "--brief", delta.to_str().unwrap()]).output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("start a fresh dispatch"), "{stderr}");
}

#[test]
fn dispatch_refuses_an_isolated_matrix_before_any_arm_launches() {
    let f = Fixture::new();
    f.git(&["remote", "add", "origin", "git@github.com:acme/x.git"]);
    let config = isolation_config(&f, json!({"localRemotes": ["github.com/acme/"] }));
    let mut cmd = f.cmd();
    cmd.env("REPORT_CONFIG", &config);
    let agy_arm = format!("agy:{AGY_MODEL}");
    let refused =
        dispatch_with_config(&f, &mut cmd, &["--mode", "review", "--arm", "vibe:model-x@low", "--arm", &agy_arm], 1);
    assert_eq!(refused["data"], json!({"outcome": "isolated_repo", "executor": "agy", "matched": "github.com/acme"}));
    assert!(!f.state.join("runs").exists());
    assert!(!f.state.join("launch-args").exists());
}

#[test]
fn dispatch_discovers_isolation_config_via_xdg_and_expands_tilde_paths() {
    let f = Fixture::new();
    f.git(&["remote", "add", "origin", "git@github.com:acme/x.git"]);

    // No config (and relative XDG_CONFIG_HOME ignored per XDG spec) leaves dispatch unchanged.
    let mut cmd = f.cmd();
    cmd.env("XDG_CONFIG_HOME", "relative-xdg");
    let launched = dispatch_with_config(&f, &mut cmd, &["--executor", "agy", "--model", AGY_MODEL], 0);
    assert!(launched["data"]["run_id"].as_str().is_some(), "{launched}");

    // Absolute XDG_CONFIG_HOME discovers $XDG_CONFIG_HOME/agent-report/config.json.
    let xdg = f.root.join("xdg");
    fs::create_dir_all(xdg.join("agent-report")).unwrap();
    fs::write(xdg.join("agent-report/config.json"), r#"{"localRemotes":["github.com/acme/"]}"#).unwrap();
    let mut cmd = f.cmd();
    cmd.env("XDG_CONFIG_HOME", &xdg);
    let refused = dispatch_with_config(&f, &mut cmd, &["--executor", "agy", "--model", AGY_MODEL], 1);
    assert_eq!(refused["data"]["outcome"], "isolated_repo", "{refused}");
}

#[test]
fn malformed_agent_report_config_fails_closed_for_gated_executors_only() {
    let f = Fixture::new();
    f.git(&["remote", "add", "origin", "git@github.com:acme/x.git"]);
    let config = f.root.join("agent-report-config.json");
    for body in [
        "not json".to_string(),
        r#"[]"#.to_string(),
        r#"{"localPaths": "nope"}"#.to_string(),
        r#"{"localRemotes": [""]}"#.to_string(),
        r#"{"localRemotes": ["https://"]}"#.to_string(),
        r#"{"localRemotes": ["github.com/acme/"], "claudeGateways": [" "]}"#.to_string(),
        r#"{"localRemotes": ["github.com/acme/"], "claudeGateways": ["/"]}"#.to_string(),
        // Duplicate recognized keys must fail instead of silently collapsing.
        r#"{"localPaths":[],"localPaths":[]}"#.to_string(),
        r#"{"localRemotes":["github.com/acme/"],"claudeGateways":[],"claudeGateways":["https://gateway.example.test"]}"#
            .to_string(),
        // A positional JSON array would deserialize into the struct's fields; the config
        // must be an object, so it fails naming the file instead of matching the checkout.
        json!([[f.root], [], ["https://gateway.example.test"]]).to_string(),
    ] {
        fs::write(&config, &body).unwrap();
        let mut cmd = f.cmd();
        cmd.env("REPORT_CONFIG", &config);
        let failed = dispatch_with_config(&f, &mut cmd, &["--executor", "agy", "--model", AGY_MODEL], 1);
        assert!(failed["data"].is_null(), "{body}: {failed}");
        let error = failed["error"].as_str().unwrap();
        assert!(error.contains(config.to_str().unwrap()), "{body}: {error}");
        assert!(!error.contains("isolated_repo"), "{body}: {error}");
        assert!(!f.state.join("runs").exists(), "{body}");
    }

    // A claude arm reads the config whenever one exists, so a malformed config
    // fails it even when a gateway is set.
    fs::write(&config, "not json").unwrap();
    let mut cmd = f.cmd();
    cmd.env("REPORT_CONFIG", &config).env("ANTHROPIC_BASE_URL", "https://gateway.example.test");
    let failed = dispatch_with_config(&f, &mut cmd, &["--executor", "claude"], 1);
    assert!(failed["data"].is_null(), "{failed}");
    assert!(failed["error"].as_str().unwrap().contains(config.to_str().unwrap()), "{failed}");
    assert!(!f.state.join("runs").exists());

    // Vibe never reads the config, even when it is malformed.
    let mut cmd = f.cmd();
    cmd.env("REPORT_CONFIG", &config);
    let launched = dispatch_with_config(&f, &mut cmd, &["--executor", "vibe"], 0);
    assert!(launched["data"]["run_id"].as_str().is_some(), "{launched}");

    // REPORT_CONFIG must point at an existing file and expands `~`.
    let g = Fixture::new();
    let missing = g.root.join("missing-config.json");
    let mut cmd = g.cmd();
    cmd.env("REPORT_CONFIG", &missing);
    let failed = dispatch_with_config(&g, &mut cmd, &["--executor", "agy", "--model", AGY_MODEL], 1);
    assert!(failed["error"].as_str().unwrap().contains(missing.to_str().unwrap()), "{failed}");
    assert!(!g.state.join("runs").exists());

    let home = g.root.join("fixture-home");
    fs::create_dir_all(&home).unwrap();
    fs::write(home.join("custom-report.json"), json!({"localPaths": [g.root]}).to_string()).unwrap();
    let mut cmd = g.cmd();
    cmd.env("REPORT_CONFIG", "~/custom-report.json");
    let refused = dispatch_with_config(&g, &mut cmd, &["--executor", "agy", "--model", AGY_MODEL], 1);
    assert_eq!(refused["data"]["outcome"], "isolated_repo");
    assert!(!g.state.join("runs").exists());

    // An unreadable default config path (e.g. a directory) fails closed instead of bypassing.
    let bad_default = home.join(".config/agent-report/config.json");
    fs::create_dir_all(&bad_default).unwrap();
    let mut cmd = g.cmd();
    let failed = dispatch_with_config(&g, &mut cmd, &["--executor", "agy", "--model", AGY_MODEL], 1);
    assert!(failed["error"].as_str().unwrap().contains(bad_default.to_str().unwrap()), "{failed}");
    assert!(!g.state.join("runs").exists());
}
