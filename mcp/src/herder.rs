mod checkout;
mod dispatch;
mod policy;
mod wait;
mod writer;

pub use self::policy::Companion;
use self::policy::{Executor, ResolvedRoute};
use crate::{ReportArgs, StatusArgs, WorkStatusArgs};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    fmt,
    num::NonZeroU32,
    path::{Path, PathBuf},
    process::{Command, ExitStatus},
};

const INCOMPLETE_LOOKUP: &str =
    "Some Herder records could not be read. Run lookup is incomplete for the configured checkout";
const CLI_PROTOCOL_ERROR: HerderUnavailable =
    HerderUnavailable("Herder returned an invalid JSON response. Check that Herder and herder-mcp are compatible");
const CLI_OBSERVED_ATTEMPT_MISSING: HerderUnavailable = HerderUnavailable(
    "The configured Herder CLI is older than herder-mcp. Install matching versions of Herder and herder-mcp",
);
const CLI_START_ERROR: HerderUnavailable =
    HerderUnavailable("Could not start Herder. Check the configured executable and checkout directory");

#[derive(Debug)]
pub struct HerderUnavailable(&'static str);

impl fmt::Display for HerderUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for HerderUnavailable {}

#[derive(Debug)]
pub struct RunNotFound;

impl fmt::Display for RunNotFound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Could not resolve or read this run in the configured checkout")
    }
}

impl std::error::Error for RunNotFound {}

#[derive(Deserialize)]
struct Envelope {
    ok: bool,
    data: Value,
    error: Option<String>,
    #[serde(skip)]
    exit_code: i32,
}

impl Envelope {
    fn parse(status: ExitStatus, stdout: &[u8]) -> Result<Self> {
        let exit_code =
            status.code().context(HerderUnavailable("Herder exited unexpectedly. Check the configured executable"))?;
        let mut reply: Self = serde_json::from_slice(stdout).map_err(|_| CLI_PROTOCOL_ERROR)?;
        ensure!(reply.ok == (exit_code == 0), CLI_PROTOCOL_ERROR);
        reply.exit_code = exit_code;
        Ok(reply)
    }

    fn observation(self) -> Result<Self> {
        ensure!(
            self.exit_code != 2,
            HerderUnavailable(
                "Herder rejected the observation command. Check that Herder and herder-mcp are compatible"
            )
        );
        ensure!(
            self.error.is_none() && self.exit_code <= 1,
            HerderUnavailable(
                "Herder could not complete the observation. Check the configured checkout, Git, and state directory with the Herder CLI"
            )
        );
        Ok(self)
    }

    fn exact_observation(self) -> Result<Self> {
        let reply = self.observation()?;
        if reply.data["outcome"] == "not_found" {
            ensure!(!reply.ok, CLI_PROTOCOL_ERROR);
            bail!(RunNotFound);
        }
        Ok(reply)
    }

    fn diagnostic(&self) -> &str {
        self.error.as_deref().or_else(|| self.data["message"].as_str()).unwrap_or("Herder command failed")
    }

    fn decode<T: serde::de::DeserializeOwned>(self) -> Result<T> {
        serde_json::from_value(self.data).map_err(|_| anyhow::anyhow!(CLI_PROTOCOL_ERROR))
    }
}

#[derive(Deserialize)]
struct Run {
    id: String,
    repo: PathBuf,
    #[serde(default)]
    source_repo: Option<PathBuf>,
    attempt: NonZeroU32,
}

impl Run {
    fn matches_repo(&self, scope: &Path) -> bool {
        self.repo == scope || self.source_repo.as_deref() == Some(scope)
    }
}

// The CLI reply decodes with `Option` so an older CLI gets a version diagnostic after the reply otherwise validates.
#[derive(Deserialize)]
struct ObservedRun<Attempt = NonZeroU32> {
    run: Run,
    observation: Observation,
    observed_attempt: Attempt,
    report: Option<Report>,
}

impl ObservedRun {
    fn status(&self) -> Value {
        json!({
            "outcome": "found", "run_id": self.run.id, "attempt": self.observed_attempt,
            "observation": self.observation,
        })
    }
}

/// The structured failure evidence a terminal observation carries. Every field is optional on the
/// wire so a non-terminal observation stays byte-identical, and the whole detail is re-serialized
/// so no field the CLI emitted is dropped at this boundary.
#[derive(Clone, Deserialize, Serialize)]
struct FailureDetail {
    class: String,
    retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    http_status: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_seconds: Option<u64>,
    summary: String,
}

#[derive(Deserialize, Serialize)]
struct Observation {
    state: WorkerState,
    evidence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rate_limited: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_seconds: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failure: Option<FailureDetail>,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum WorkerState {
    Starting,
    Running,
    Blocked,
    Finished,
    Failed,
    Stopped,
    Unknown,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Report {
    Available {
        content: String,
    },
    Missing {
        #[serde(rename = "message")]
        _message: String,
    },
}

#[derive(Deserialize)]
struct Listing {
    runs: Vec<ListEntry>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ListEntry {
    // The full observation carries structured failure evidence, so the readable arm is boxed to
    // keep an unreadable entry from paying for it.
    Readable { run: NamedRun, observation: Box<Observation>, observed_attempt: Option<NonZeroU32> },
    Unreadable { outcome: String },
}

#[derive(Deserialize)]
struct NamedRun {
    #[serde(flatten)]
    run: Run,
    name: String,
}

#[derive(Default)]
struct NameLookup {
    matches: Vec<ObservedRun>,
    incomplete: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkStatus {
    goal: String,
    repo: PathBuf,
    revision: u64,
    assignment: Nullable<WorkAssignment>,
    runs: Vec<WorkRun>,
    history: WorkHistory,
    incomplete: bool,
    next_action: NextAction,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkHistory {
    terminal: u64,
    uninspected: u64,
}

/// A JSON object the CLI emits as `null` when empty, validated only as an object.
type JsonFields = serde_json::Map<String, Value>;

/// A field the CLI emits as `null` when absent; its presence is still required by the record's
/// own `deny_unknown_fields`, so a dropped key fails closed instead of becoming a silent `None`.
#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum Nullable<T> {
    Null(()),
    Present(T),
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkAssignment {
    task: String,
    owner: String,
    assigned_at: String,
    link: Nullable<WorkLink>,
    link_status: Nullable<String>,
    ready_to_link_seconds: Nullable<u64>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkLink {
    run_id: String,
    attempt: NonZeroU32,
    linked_at: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkRun {
    id: String,
    name: String,
    executor: String,
    created_at: String,
    attempt: NonZeroU32,
    dispatch_confirmed: bool,
    observation: Nullable<JsonFields>,
    progress: Nullable<JsonFields>,
    step: Nullable<JsonFields>,
    previous_step: Nullable<JsonFields>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct NextAction {
    kind: String,
    owner: Nullable<String>,
}

impl Companion {
    fn cli_command(&self, repo: &Path, args: &[&OsStr]) -> Command {
        let mut command = Command::new(&self.herder);
        command.current_dir(repo).arg("--json").args(args);
        command
    }

    fn cli(&self, repo: &Path, args: &[&OsStr]) -> Result<Envelope> {
        let output = self.cli_command(repo, args).output().map_err(|_| CLI_START_ERROR)?;
        Envelope::parse(output.status, &output.stdout)
    }

    fn observation_cli(&self, repo: &Path, args: &[&OsStr]) -> Result<Envelope> {
        self.cli(repo, args)?.observation()
    }

    pub fn read_status(&self, args: StatusArgs) -> Result<Value> {
        let repo = self.resolve_repo(args.repo.as_deref())?;
        match (args.run_id, args.goal, args.name) {
            (Some(id), None, None) => Ok(self.read_run(&repo, "status", &id)?.status()),
            (None, Some(goal), Some(name)) => {
                let lookup = self.lookup(&repo, &goal, &name)?;
                Ok(match (lookup.matches.as_slice(), lookup.incomplete) {
                    (runs, true) => {
                        json!({ "outcome": "incomplete", "run_ids": ids(runs), "error": INCOMPLETE_LOOKUP })
                    }
                    ([], false) => json!({ "outcome": "not_found_yet" }),
                    ([run], false) => run.status(),
                    (runs, false) => json!({ "outcome": "ambiguous", "run_ids": ids(runs) }),
                })
            }
            _ => bail!("supply either run_id alone or goal and name together"),
        }
    }

    pub fn read_work_status(&self, args: WorkStatusArgs) -> Result<Value> {
        let repo = self.resolve_repo(args.repo.as_deref())?;
        validate_label("goal", &args.goal)?;
        let reply = self.observation_cli(
            &repo,
            &["work".as_ref(), "show".as_ref(), "--repo".as_ref(), repo.as_os_str(), "--".as_ref(), args.goal.as_ref()],
        )?;
        ensure!(reply.ok, CLI_PROTOCOL_ERROR);
        // Every nested record is a strict struct, so an unexpected or missing field is this
        // protocol error rather than something re-checked by hand here.
        let view: WorkStatus = reply.decode()?;
        ensure!(view.goal == args.goal && view.repo == repo, CLI_PROTOCOL_ERROR);
        Ok(json!(view))
    }

    pub fn read_report(&self, args: ReportArgs) -> Result<Value> {
        let repo = self.resolve_repo(args.repo.as_deref())?;
        let entry = self.read_run(&repo, "report", &args.run_id)?;
        let report = entry.report.context(CLI_PROTOCOL_ERROR)?;
        let (outcome, message, content) = match report {
            Report::Available { content } if !content.is_empty() => ("available", None, Some(content)),
            Report::Available { .. } | Report::Missing { .. } => ("missing", Some("no report yet"), None),
        };
        let mut result = json!({
            "outcome": outcome, "message": message, "run_id": entry.run.id,
            "attempt": entry.run.attempt, "observation": entry.observation, "report": content,
        });
        if entry.observed_attempt != entry.run.attempt {
            result["observed_attempt"] = json!(entry.observed_attempt);
        }
        Ok(result)
    }

    fn read_run(&self, repo: &Path, action: &str, id: &str) -> Result<ObservedRun> {
        let reply = self.observe_exact_run(repo, action, id, &[])?;
        let ok = reply.ok;
        let ObservedRun::<Option<_>> { run, observation, observed_attempt, report } = reply.decode()?;
        ensure!(run.id == id && run.matches_repo(repo), CLI_PROTOCOL_ERROR);
        let observed_attempt = observed_attempt.context(CLI_OBSERVED_ATTEMPT_MISSING)?;
        let missing_report = matches!(report, Some(Report::Missing { .. }));
        ensure!(ok || (action == "report" && missing_report), CLI_PROTOCOL_ERROR);
        Ok(ObservedRun { run, observation, observed_attempt, report })
    }

    fn observe_exact_run(&self, repo: &Path, action: &str, id: &str, flags: &[&OsStr]) -> Result<Envelope> {
        self.cli(repo, &exact_args(repo, action, id, flags)?)?.exact_observation()
    }

    fn lookup(&self, repo: &Path, goal: &str, name: &str) -> Result<NameLookup> {
        validate_label("goal", goal)?;
        validate_label("name", name)?;
        let reply = self.observation_cli(
            repo,
            &["ls".as_ref(), "--repo".as_ref(), repo.as_os_str(), format!("--goal={goal}").as_ref()],
        )?;
        ensure!(reply.ok, CLI_PROTOCOL_ERROR);
        let listing: Listing = reply.decode()?;
        let mut lookup = NameLookup::default();
        for entry in listing.runs {
            match entry {
                ListEntry::Readable { run, observation, observed_attempt } => {
                    ensure!(run.run.matches_repo(repo), CLI_PROTOCOL_ERROR);
                    let observed_attempt = observed_attempt.context(CLI_OBSERVED_ATTEMPT_MISSING)?;
                    if run.name == name {
                        lookup.matches.push(ObservedRun {
                            run: run.run,
                            observation: *observation,
                            observed_attempt,
                            report: None,
                        });
                    }
                }
                ListEntry::Unreadable { outcome } if outcome == "incomplete" => lookup.incomplete = true,
                ListEntry::Unreadable { .. } => bail!(CLI_PROTOCOL_ERROR),
            }
        }
        Ok(lookup)
    }
}

fn exact_args<'a>(repo: &'a Path, action: &'a str, id: &'a str, flags: &[&'a OsStr]) -> Result<Vec<&'a OsStr>> {
    ensure!(!id.trim().is_empty(), "run_id must be nonempty");
    ensure!(!id.contains('\0'), RunNotFound);
    let mut args = vec![action.as_ref(), "--repo".as_ref(), repo.as_os_str()];
    args.extend_from_slice(flags);
    args.extend_from_slice(&["--".as_ref(), id.as_ref()]);
    Ok(args)
}

fn validate_label(field: &str, value: &str) -> Result<()> {
    ensure!(!value.trim().is_empty() && !value.contains('\0'), "{field} must be nonempty and cannot contain NUL");
    Ok(())
}

fn ids(runs: &[ObservedRun]) -> Vec<&str> {
    runs.iter().map(|entry| entry.run.id.as_str()).collect()
}
