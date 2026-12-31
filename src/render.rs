use crate::{
    doctor::CheckStatus,
    domain::{AttemptUsage, Executor, FreshVerification, Observation, ObservedVerification, Run, State, Verdict},
    output::{CheckedLaunchVerification, LaunchOutcome, Launched, ListEntry, Output, RunDetail, Tail},
};
use anyhow::Result;
use serde_json::{Value, json};
use std::{collections::BTreeMap, io::IsTerminal};

pub fn emit(json_output: bool, result: Result<(Output, i32)>, failure_code: i32) -> ! {
    let (data, error, code) = match result {
        Ok((output, code)) if json_output => (data(&output), None, code),
        Err(error) if json_output && error.is::<crate::store::ScopedNotFound>() => {
            (json!({"outcome":"not_found"}), None, failure_code)
        }
        Err(error) if json_output && error.is::<crate::dispatch_request::Conflict>() => {
            (json!({"outcome":"request_conflict"}), None, failure_code)
        }
        Err(error) if json_output && error.is::<crate::guard::DispatchDenied>() => {
            (json!(error.downcast_ref::<crate::guard::DispatchDenied>()), None, failure_code)
        }
        Err(error) if json_output && error.is::<crate::store::RepoNotRoot>() => {
            (json!({"outcome":"checkout_mismatch","reason":"root"}), Some(format!("{error:#}")), failure_code)
        }
        Err(error) if json_output => (Value::Null, Some(format!("{error:#}")), failure_code),
        Ok((output, code)) => {
            human(&output);
            std::process::exit(code)
        }
        Err(error) => {
            eprintln!("{error:#}");
            std::process::exit(failure_code)
        }
    };
    println!("{}", json!({"ok":code == 0,"data":data,"error":error}));
    std::process::exit(code)
}

fn data(output: &Output) -> Value {
    match output {
        Output::Doctor(doctor) => json!(doctor),
        Output::Context(context) => json!(context),
        Output::Work(work) => json!(work),
        Output::Ls { runs, summary, verification_summary } => {
            json!({"runs":runs,"summary":summary,"verification_summary":verification_summary})
        }
        Output::Wait { runs, message, timed_out } => json!({"runs":runs,"message":message,"timed_out":timed_out}),
        Output::Launch(launched) => launch_data(launched),
        Output::Replayed { run_id } => json!({"outcome":"replayed","run_id":run_id}),
        Output::GuardVerification(verification) => json!(verification),
        Output::CheckedLaunch { launched, verification } => {
            let mut data = launch_data(launched);
            data["verification"] = match verification {
                CheckedLaunchVerification::Verified(result) => json!({
                    "attempt":result.attempt, "verdict":result.verdict, "scope":result.scope, "commands":result.commands
                }),
                CheckedLaunchVerification::Skipped { attempt, message } => {
                    json!({"attempt":attempt,"verdict":null,"message":message})
                }
            };
            data
        }
        Output::Launches { runs, error } => {
            json!({"runs":runs.iter().map(launch_data).collect::<Vec<_>>(),"error":error})
        }
        Output::Run { run, observation, detail } => run_data(run, observation, detail),
        Output::Gc(report) => json!(report),
        Output::Message(message) | Output::Rejection(message) => json!({"message":message}),
    }
}

/// One match on `detail` decides which keys exist, so two `RunDetail` shapes can never both
/// contribute one.
fn run_data(run: &Run, observation: &Observation, detail: &RunDetail) -> Value {
    let mut data = json!({
        "run": run,
        "observation": observation,
        "observed_attempt": run.launch_attempt(),
        "report": match detail {
            RunDetail::Report { path, content: Some(content) } => json!({"path": path, "content": content}),
            RunDetail::Report { path, content: None } => json!({"path": path, "message": "no report yet"}),
            _ => Value::Null,
        },
    });
    match detail {
        RunDetail::Status { progress, tail, .. } => {
            data["verification"] = json!(run.observed_verification());
            data["progress"] = json!(progress);
            if let Some(tail) = tail {
                data["tail"] = tail_data(tail);
            }
        }
        RunDetail::Verify(summary) => {
            data["verification"] = json!(summary.verification);
            data["changed_files"] = json!(summary.changed_files);
        }
        RunDetail::Report { .. } | RunDetail::Stop | RunDetail::Resume | RunDetail::Clean { .. } => {}
    }
    data
}

/// The same five keys for every variant, empty where nothing was read.
fn tail_data(tail: &Tail) -> Value {
    let mut data = json!({"path": null, "lines": [], "events": [], "hooks_hidden": 0, "message": null});
    match tail {
        Tail::Lines(view) => {
            data["path"] = json!(view.path);
            data["lines"] = json!(view.lines);
            data["events"] = json!(view.events);
            data["hooks_hidden"] = json!(view.hooks_hidden);
        }
        Tail::Unavailable(path, message) => {
            data["path"] = json!(path);
            data["message"] = json!(message);
        }
        Tail::NoStream(message) => data["message"] = json!(message),
    }
    data
}

fn launch_data(Launched { run, outcome }: &Launched) -> Value {
    let (launch_error, pane_error) = match outcome {
        LaunchOutcome::Started => (None, None),
        LaunchOutcome::LaunchFailed(error) => (Some(error), None),
        LaunchOutcome::PaneFailed(error) => (None, Some(error)),
    };
    json!({"run_id":run.id,"run":run,"launch_error":launch_error,"pane_error":pane_error})
}

fn print_launch(Launched { run, outcome }: &Launched) {
    println!("{}\t{}", run.id, run.name.escape_debug().to_string().escape_debug());
    if let LaunchOutcome::LaunchFailed(error) | LaunchOutcome::PaneFailed(error) = outcome {
        eprintln!("{error}");
    }
}

fn human(output: &Output) {
    let terminal = std::io::stdout().is_terminal();
    let color = terminal && std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty());
    match output {
        Output::Context(context) => println!("{}", json!(context)),
        Output::Work(work) => print!("{work}"),
        Output::Replayed { run_id } => println!("{run_id}\treplayed"),
        Output::GuardVerification(verification) => println!("{}", json!(verification)),
        Output::Doctor(doctor) => {
            for executor in &doctor.executors {
                for check in &executor.checks {
                    let item = format!("{}: {}", executor.executor.as_str(), check.item.escape_debug());
                    print_check(&item, &check.status);
                }
            }
            if doctor.executors.iter().any(|e| e.executor == Executor::Claude) {
                let profile = doctor.claude_profile.as_deref().unwrap_or("none");
                println!("claude profile: {}", profile.escape_debug());
            }
            print_check("rex", &doctor.rex);
        }
        Output::Ls { runs, summary, verification_summary } => {
            if terminal {
                let rows = runs
                    .iter()
                    .map(|entry| match entry {
                        ListEntry::Broken { run_id, error } => [
                            run_id.escape_debug().to_string(),
                            "-".into(),
                            "-".into(),
                            "-".into(),
                            "broken".into(),
                            "-".into(),
                            "-".into(),
                            error.escape_debug().to_string(),
                            "-".into(),
                        ],
                        ListEntry::Incomplete { .. } => {
                            ["-", "-", "-", "-", "incomplete", "-", "-", "unreadable run records", "-"]
                                .map(str::to_owned)
                        }
                        ListEntry::Run { run, observation, verification, .. } => {
                            terminal_run_row(run, observation.state(), verification)
                        }
                    })
                    .collect::<Vec<_>>();
                println!("{}", table(&rows, color));
            } else {
                for entry in runs {
                    match entry {
                        ListEntry::Broken { run_id, error } => {
                            println!("{}\tbroken\t{}", run_id.escape_debug(), error.escape_debug());
                        }
                        ListEntry::Incomplete { .. } => {
                            eprintln!("listing incomplete: some run records could not be read")
                        }
                        ListEntry::Run { run, observation, .. } => {
                            println!("{}", tsv_run_row(run, observation.state()));
                        }
                    }
                }
            }
            let counts = |states: &BTreeMap<&str, usize>| {
                states.iter().map(|(state, count)| format!("{state} {count}")).collect::<Vec<_>>().join(", ")
            };
            for (executor, states) in summary {
                let total: usize = states.values().sum();
                println!("{executor}: {total} runs ({})", counts(states));
            }
            if terminal {
                for (kind, results) in verification_summary {
                    println!("{kind} checks: {}", counts(results));
                }
            }
        }
        Output::Wait { runs, message, .. } => {
            for run in runs {
                println!(
                    "{}\t{}\t{}\t{}",
                    run.id.escape_debug(),
                    run.name.escape_debug().to_string().escape_debug(),
                    run.state.as_str(),
                    run.report_path.escape_debug()
                );
            }
            if let Some(message) = message {
                eprintln!("{message}");
            }
            for run in runs {
                if let Some(progress) = &run.progress {
                    let label = progress.kind.replace('_', " ");
                    eprint!("{} attempt {}: {label}", run.id.escape_debug(), progress.attempt);
                    if let Some(updated) = &progress.updated {
                        eprint!(" (evidence updated {}, {}s ago)", updated.updated_at, updated.age_seconds);
                    }
                    if let Some(cause) = progress.cause {
                        eprint!(" ({})", cause.as_str());
                    }
                    eprintln!();
                }
            }
        }
        Output::Launch(launched) => print_launch(launched),
        Output::CheckedLaunch { launched, verification } => {
            print_launch(launched);
            match verification {
                CheckedLaunchVerification::Verified(result) => {
                    eprint!("{}", verification_text(&launched.run.name, result, color));
                }
                CheckedLaunchVerification::Skipped { attempt, message } => {
                    eprintln!("{} attempt {attempt}: verification skipped: {message}", launched.run.id.escape_debug());
                }
            }
        }
        Output::Launches { runs, error } => {
            runs.iter().for_each(print_launch);
            if let Some(error) = error {
                eprintln!("{error}");
            }
        }
        Output::Gc(report) => print_gc(report),
        Output::Message(message) => println!("{message}"),
        Output::Rejection(message) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&json!({"message":message})).expect("JSON value is serializable")
            );
        }
        Output::Run { run, observation, detail } => match detail {
            RunDetail::Status { dir, tail, .. } => {
                let state_label = if run.accept_with.is_some() { "worker state" } else { "state" };
                println!("{state_label}: {}", observation.state().as_str());
                if let Some(cause) = observation.cause() {
                    println!("cause: {}", cause.as_str());
                }
                println!("evidence:");
                for line in observation.evidence().lines() {
                    println!("  {line}");
                }
                println!(
                    "executor: {}\nattempt: {}\nrun dir: {}\nreport path: {}",
                    run.launch.target().executor().as_str(),
                    run.launch_attempt(),
                    dir.display(),
                    dir.join(run.report_name()).display()
                );
                if run.launch_attempt() != run.attempt {
                    println!("report attempt: {}", run.attempt);
                    if let Some(verdict) = run.ordinary_verdict(run.attempt) {
                        println!("verdict for attempt {}: {}", run.attempt, verdict.as_str());
                    }
                }
                let latest = run.ordinary_verdict(run.launch_attempt());
                if run.accept_with.is_some() {
                    if let Some(receipt) = &run.protected_verification {
                        let label = if run.observed_acceptance().is_some() {
                            "protected acceptance"
                        } else {
                            println!("protected acceptance: none for attempt {}", run.launch_attempt());
                            "saved protected acceptance"
                        };
                        let verdict = match receipt.verdict {
                            Verdict::Pass => "PASS",
                            Verdict::Fail => "FAIL",
                        };
                        println!("{label}: {verdict} (attempt {}, verified_at {})", receipt.attempt, receipt.timestamp);
                    } else {
                        println!("protected acceptance: not yet recorded");
                    }
                    if let Some(verdict) = latest {
                        println!("latest ordinary verification verdict: {}", verdict.as_str());
                    }
                } else {
                    println!("latest verdict: {}", latest.map(|v| v.as_str()).unwrap_or("none"));
                }
                println!("{}", status_effort_line(run));
                if let Some(usage) = run.attempt_usage(run.launch_attempt()) {
                    println!("{}", status_usage_line(usage));
                }
                match tail {
                    Some(Tail::Unavailable(_, message) | Tail::NoStream(message)) => println!("{message}"),
                    Some(Tail::Lines(view)) => {
                        println!("tail: {}", view.path);
                        for line in &view.lines {
                            println!("  {line}");
                        }
                    }
                    None => {}
                }
            }
            RunDetail::Report { path, content } => {
                println!("{path}");
                if let Some(content) = content {
                    print!("{content}");
                } else {
                    eprintln!("no report yet; state=\"{}\"", observation.state().as_str());
                }
            }
            RunDetail::Resume => {
                println!(
                    "{} attempt {}: {}",
                    run.id.escape_debug(),
                    run.launch_attempt(),
                    observation.state().as_str()
                );
            }
            RunDetail::Verify(summary) => {
                if let Some(id) = &summary.fresh.reused_from {
                    println!("checks: reused from {}", id.escape_debug());
                }
                print!("{}", verification_text(&run.name, &summary.fresh, color));
            }
            RunDetail::Stop => {
                println!("{}: {}", run.id.escape_debug(), observation.state().as_str());
                if observation.state() != State::Stopped {
                    println!("{}", observation.evidence());
                }
            }
            RunDetail::Clean { removed } => {
                if *removed {
                    println!("cleaned worktree for {}: {}", run.id.escape_debug(), run.repo.display());
                } else {
                    println!("worktree for {} was already removed: {}", run.id.escape_debug(), run.repo.display());
                }
            }
        },
    }
}

fn print_gc(report: &crate::gc::Report) {
    if report.dry_run {
        println!("dry run: nothing deleted");
    }
    println!("runs compacted: {}", report.runs_compacted);
    println!("runs pruned: {}", report.runs_pruned);
    println!("sessions pruned: {}", report.sessions_pruned);
    println!("requests pruned: {}", report.requests_pruned);
    println!("bytes reclaimed: {}", report.bytes_reclaimed);
    println!(
        "skipped: {} live, {} worktree, {} referenced",
        report.skipped_live, report.skipped_worktree, report.skipped_referenced
    );
    for failure in &report.errors {
        eprintln!("gc: {failure}");
    }
}

fn paint(text: &str, code: &str, enabled: bool) -> String {
    if enabled && !code.is_empty() { format!("\x1b[{code}m{text}\x1b[0m") } else { text.to_owned() }
}

fn tsv_run_row(run: &Run, state: State) -> String {
    format!(
        "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
        run.id,
        if run.name == run.id { "-" } else { &run.name }.escape_debug(),
        run.goal.as_deref().unwrap_or("-").escape_debug(),
        run.launch.target().executor().as_str(),
        state.as_str(),
        run.launch_attempt(),
        run.model.as_deref().unwrap_or("-").escape_debug(),
        run.effective_effort().unwrap_or("-").escape_debug()
    )
}

fn status_effort_line(run: &Run) -> String {
    let effective = run.effective_effort();
    let initial = run.requested_effort.as_deref();
    if effective != initial {
        format!(
            "requested effort: {} (initial: {})",
            effective.unwrap_or("-").escape_debug(),
            initial.unwrap_or("-").escape_debug()
        )
    } else {
        format!("requested effort: {}", effective.unwrap_or("-").escape_debug())
    }
}

fn status_usage_line(usage: &AttemptUsage) -> String {
    let mut line = format!("usage: attempt {} via {}", usage.attempt, usage.source);
    if let Some(model) = &usage.effective_model {
        line.push_str(&format!(" model={}", model.escape_debug()));
    }
    if let (Some(input), Some(output)) = (usage.input_tokens, usage.output_tokens) {
        line.push_str(&format!(" tokens={input}in/{output}out"));
        if let Some(read) = usage.cache_read_tokens {
            line.push_str(&format!(" cache_read={read}"));
        }
        if let Some(write) = usage.cache_write_tokens {
            line.push_str(&format!(" cache_write={write}"));
        }
    }
    if let Some(cost) = usage.cost_usd {
        line.push_str(&format!(" cost_usd={cost}"));
    }
    if let Some(reason) = &usage.unknown_reason {
        line.push_str(&format!(" unknown={reason}"));
    }
    line
}

fn terminal_run_row(run: &Run, state: State, verification: &ObservedVerification) -> [String; 9] {
    let verdict = verification.label();
    [
        run.id.escape_debug().to_string(),
        if run.name == run.id { "-" } else { &run.name }.escape_debug().to_string(),
        run.goal.as_deref().unwrap_or("-").escape_debug().to_string(),
        run.launch.target().executor().as_str().into(),
        state.as_str().into(),
        run.launch_attempt().to_string(),
        if verification.kind == "protected" { format!("host {verdict}") } else { verdict.into() },
        run.model.as_deref().unwrap_or("-").escape_debug().to_string(),
        run.effective_effort().unwrap_or("-").escape_debug().to_string(),
    ]
}

/// The two columns whose cells carry a colour, by index: the state and the verdict.
const STATE_COLUMN: usize = 4;
const VERDICT_COLUMN: usize = 6;

/// The ANSI colour for one cell: `-` is always dim, a state is coloured by its kind, and a
/// verdict by pass or fail (with the `host ` prefix the protected acceptance carries).
fn cell_code(index: usize, value: &str) -> &'static str {
    if value == "-" {
        return "2";
    }
    match index {
        STATE_COLUMN => match value {
            "failed" | "broken" => "31",
            "starting" | "running" | "blocked" => "33",
            "unknown" => "35",
            _ => "",
        },
        VERDICT_COLUMN => match value {
            "pass" | "host pass" => "32",
            "fail" | "host fail" => "31",
            _ => "2",
        },
        _ => "",
    }
}

fn table(rows: &[[String; 9]], color: bool) -> String {
    let header = ["ID", "NAME", "GOAL", "EXECUTOR", "STATE", "ATTEMPT", "VERDICT", "MODEL", "EFFORT"];
    let mut widths = header.map(str::len);
    for row in rows {
        for (width, value) in widths.iter_mut().zip(row) {
            *width = (*width).max(value.chars().count());
        }
    }
    let mut output = String::new();
    for (index, value) in header.iter().enumerate() {
        output.push_str(value);
        if index < header.len() - 1 {
            output.push_str(&" ".repeat(widths[index] - value.len() + 2));
        }
    }
    output.push('\n');
    for row in rows {
        for (index, value) in row.iter().enumerate() {
            output.push_str(&paint(value, cell_code(index, value), color));
            if index < row.len() - 1 {
                output.push_str(&" ".repeat(widths[index] - value.chars().count() + 2));
            }
        }
        output.push('\n');
    }
    output
}

fn verification_text(name: &str, verification: &FreshVerification, color: bool) -> String {
    let (verdict, code) = match verification.verdict {
        Verdict::Pass => ("PASS", "32"),
        Verdict::Fail => ("FAIL", "31"),
    };
    let mut output =
        format!("{}  {}  attempt {}\n", paint(verdict, code, color), name.escape_debug(), verification.attempt);
    let scope = std::iter::once(("scope".to_owned(), &verification.scope));
    let commands =
        verification.commands.iter().map(|check| (format!("check  {}", check.command.escape_debug()), check));
    for (label, check) in scope.chain(commands) {
        let (result, code) = match check.exit_code {
            Some(0) => ("ok".to_owned(), "32"),
            Some(exit) => (format!("failed (exit {exit})"), "31"),
            None => ("failed (no exit code)".to_owned(), "31"),
        };
        output.push_str(&format!("  {label}  {}\n", paint(&result, code, color)));
        if check.exit_code != Some(0) {
            let mut remaining = 2000;
            let mut lines = check.output.lines();
            let mut truncated = false;
            for line in lines.by_ref().take(20) {
                let escaped = line.escape_debug().to_string();
                let prefix: String = escaped.chars().take(remaining).collect();
                remaining -= prefix.chars().count();
                output.push_str(&format!("    {prefix}\n"));
                if prefix.len() < escaped.len() {
                    truncated = true;
                    break;
                }
            }
            if truncated || lines.next().is_some() {
                output.push_str("    ... (output truncated; see run.json)\n");
            }
        }
    }
    output
}

pub fn wait_progress(run: &Run, state: State) {
    println!("{}\t{}\t{}", run.id, run.name.escape_debug(), state.as_str());
}

fn print_check(item: &str, status: &CheckStatus) {
    match status {
        CheckStatus::Present => println!("ok {item}"),
        CheckStatus::Missing(fix) => println!("missing {item}; fix: {}", fix.escape_debug()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::Check;
    use std::num::NonZeroU32;

    #[test]
    fn terminal_run_row_shows_verification_and_requested_effort() {
        let mut run: Run = serde_json::from_value(json!({
            "id": "1", "name": "review", "repo": ".", "brief": "brief.md",
            "launch": {"state": "starting", "target": {"executor": "codex"}},
            "attempt": 1, "requested_effort": "xhigh", "authorized_paths": [],
            "verifications": [], "created_at": "2026-11-23"
        }))
        .unwrap();
        let row = terminal_run_row(&run, State::Starting, &run.observed_verification());
        assert_eq!(&row[6..], &["unchecked", "-", "xhigh"]);
        run.accept_with = Some("check".into());
        assert_eq!(terminal_run_row(&run, State::Starting, &run.observed_verification())[6], "host unchecked");
    }

    #[test]
    fn ls_and_status_render_effective_effort_for_resumed_attempt_overrides() {
        let mut run: Run = serde_json::from_value(json!({
            "id": "1", "name": "review", "repo": ".", "brief": "brief.md",
            "launch": {"state": "starting", "target": {"executor": "codex"}},
            "attempt": 2, "requested_effort": "high",
            "attempt_overrides": { "2": { "effort": "low" } },
            "authorized_paths": [],
            "verifications": [], "created_at": "2026-11-23"
        }))
        .unwrap();
        let row = terminal_run_row(&run, State::Running, &run.observed_verification());
        assert_eq!(row[8], "low");
        assert_eq!(tsv_run_row(&run, State::Running), "1\treview\t-\tcodex\trunning\t2\t-\tlow");
        assert_eq!(status_effort_line(&run), "requested effort: low (initial: high)");
        // JSON wire field stays attempt 1's requested_effort untouched.
        assert_eq!(json!(&run)["requested_effort"], "high");

        // When attempt 1 had no explicit effort and attempt 2 overrides it.
        run.requested_effort = None;
        assert_eq!(terminal_run_row(&run, State::Running, &run.observed_verification())[8], "low");
        assert_eq!(tsv_run_row(&run, State::Running), "1\treview\t-\tcodex\trunning\t2\t-\tlow");
        assert_eq!(status_effort_line(&run), "requested effort: low (initial: -)");

        // When attempt 2 has no effort override, initial requested_effort is shown without parenthetical.
        run.requested_effort = Some("high".into());
        run.attempt_overrides.clear();
        assert_eq!(terminal_run_row(&run, State::Running, &run.observed_verification())[8], "high");
        assert_eq!(tsv_run_row(&run, State::Running), "1\treview\t-\tcodex\trunning\t2\t-\thigh");
        assert_eq!(status_effort_line(&run), "requested effort: high");
    }

    #[test]
    fn table_aligns_header_and_rows_before_coloring() {
        let rows = [
            ["1", "alpha", "-", "codex", "finished", "1", "fail", "-", "high"].map(str::to_owned),
            ["broken", "-", "-", "-", "broken", "-", "-", "bad record", "-"].map(str::to_owned),
        ];
        assert_eq!(
            table(&rows, false),
            "ID      NAME   GOAL  EXECUTOR  STATE     ATTEMPT  VERDICT  MODEL       EFFORT\n\
             1       alpha  -     codex     finished  1        fail     -           high\n\
             broken  -      -     -         broken    -        -        bad record  -\n"
        );
        let colored = table(&rows, true);
        assert!(
            colored.contains("codex     finished  1        \x1b[31mfail\x1b[0m     \x1b[2m-\x1b[0m           high\n")
        );
        assert!(colored.contains("\x1b[31mbroken\x1b[0m    \x1b[2m-\x1b[0m"));
        assert!(!table(&rows, false).contains('\x1b'));
    }

    #[test]
    fn table_colors_each_state_without_coloring_other_values() {
        let rows = ["starting", "running", "blocked", "failed", "unknown", "stopped"]
            .map(|state| ["id", "name", "goal", "codex", state, "1", "host pass", "model", "-"].map(str::to_owned));
        let output = table(&rows, true);
        for state in ["starting", "running", "blocked"] {
            assert!(output.contains(&format!("\x1b[33m{state}\x1b[0m")));
        }
        assert!(output.contains("\x1b[31mfailed\x1b[0m"));
        assert!(output.contains("\x1b[35munknown\x1b[0m"));
        assert!(output.contains("codex     stopped"));
        assert!(output.contains("\x1b[32mhost pass\x1b[0m"));
        assert!(!output.contains("\x1b[33mname"));
    }

    #[test]
    fn verification_layout_shows_results_and_failed_output() {
        let verification = FreshVerification {
            verdict: Verdict::Fail,
            attempt: NonZeroU32::new(2).unwrap(),
            reused_from: None,
            scope: Check { command: String::new(), exit_code: Some(1), output: "outside src/\nfile".into() },
            commands: vec![
                Check { command: "true".into(), exit_code: Some(0), output: "not displayed".into() },
                Check { command: "exit 7".into(), exit_code: Some(7), output: "first\nsecond\n".into() },
                Check { command: "signal".into(), exit_code: None, output: "no status".into() },
            ],
        };
        assert_eq!(
            verification_text("worker\nname", &verification, false),
            concat!(
                "FAIL  worker\\nname  attempt 2\n",
                "  scope  failed (exit 1)\n",
                "    outside src/\n",
                "    file\n",
                "  check  true  ok\n",
                "  check  exit 7  failed (exit 7)\n",
                "    first\n",
                "    second\n",
                "  check  signal  failed (no exit code)\n",
                "    no status\n"
            )
        );
        let colored = verification_text("worker", &verification, true);
        assert!(colored.contains("\x1b[31mFAIL\x1b[0m"));
        assert!(colored.contains("\x1b[31mfailed (exit 7)\x1b[0m"));
        assert!(colored.contains("\x1b[32mok\x1b[0m"));
        assert!(!colored.contains("not displayed"));
    }

    #[test]
    fn verification_trims_output_and_escapes_control_codes() {
        let verification = FreshVerification {
            verdict: Verdict::Fail,
            attempt: NonZeroU32::MIN,
            reused_from: None,
            scope: Check { command: String::new(), exit_code: Some(0), output: String::new() },
            commands: vec![Check {
                command: "echo\x1b".into(),
                exit_code: Some(3),
                output: format!("\x1b{}", "x".repeat(2500)),
            }],
        };
        let output = verification_text("name", &verification, false);
        assert!(!output.contains('\x1b'));
        assert!(output.contains("echo\\u{1b}"));
        assert!(output.contains("... (output truncated; see run.json)"));
        assert!(output.len() < 2200);
    }
}
