mod checkout;
mod dispatch;
mod wait;
mod writer;

use crate::{Companion, ReportArgs, StatusArgs, WorkStatusArgs};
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Executor {
    Codex,
    Vibe,
    Claude,
    Agy,
}

impl Executor {
    pub(super) fn parse(raw: &str) -> Result<Self> {
        match raw {
            "codex" => Ok(Self::Codex),
            "vibe" => Ok(Self::Vibe),
            "claude" => Ok(Self::Claude),
            "agy" => Ok(Self::Agy),
            _ => bail!("unsupported executor {raw:?}; expected one of codex, vibe, claude, agy"),
        }
    }

    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Vibe => "vibe",
            Self::Claude => "claude",
            Self::Agy => "agy",
        }
    }

    pub(super) fn validate_effort(self, effort: &str) -> Result<()> {
        match self {
            Self::Codex | Self::Claude => ensure!(
                matches!(effort, "low" | "medium" | "high" | "xhigh" | "max" | "ultra"),
                "effort {effort:?} is not supported by executor '{}'; expected one of low, medium, high, xhigh, max, ultra",
                self.as_str()
            ),
            Self::Vibe => ensure!(
                matches!(effort, "off" | "low" | "medium" | "high" | "xhigh" | "max"),
                "effort {effort:?} is not supported by executor 'vibe'; expected one of off, low, medium, high, xhigh, max"
            ),
            Self::Agy => bail!("executor 'agy' does not accept effort; select effort via the model slug instead"),
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ResolvedRoute {
    pub(super) executor: Executor,
    pub(super) model: Option<String>,
    pub(super) effort: Option<String>,
}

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
    attempt: NonZeroU32,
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

#[derive(Deserialize, Serialize)]
struct Observation {
    state: WorkerState,
    evidence: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<String>,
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
    Readable { run: NamedRun, observation: Observation, observed_attempt: Option<NonZeroU32> },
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
    assignment: Value,
    runs: Vec<Value>,
    history: WorkHistory,
    incomplete: bool,
    next_action: Value,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkHistory {
    terminal: u64,
    uninspected: u64,
}

impl Companion {
    pub fn validate(&mut self) -> Result<()> {
        self.herder = self.herder.canonicalize().context("resolve --herder")?;
        ensure!(self.herder.is_file(), "--herder must be an executable file");

        ensure!(
            self.repo.is_some() || !self.allow_roots.is_empty(),
            "at least one of --repo or --allow-root is required"
        );
        if let Some(repo) = &mut self.repo {
            *repo = repo.canonicalize().context("resolve --repo")?;
            ensure!(repo.is_dir(), "--repo must be a directory");
        }
        let mut canonical_roots = Vec::with_capacity(self.allow_roots.len());
        for root in &self.allow_roots {
            let canonical = root.canonicalize().with_context(|| format!("resolve --allow-root {}", root.display()))?;
            ensure!(canonical.is_dir(), "--allow-root must be a directory: {}", root.display());
            if !canonical_roots.contains(&canonical) {
                canonical_roots.push(canonical);
            }
        }
        self.allow_roots = canonical_roots;

        let default_executor = Executor::parse(&self.executor)?;
        self.executor = default_executor.as_str().to_owned();
        if self.allow_executors.is_empty() {
            self.allow_executors.push(self.executor.clone());
        } else {
            let mut deduped = Vec::with_capacity(self.allow_executors.len());
            for exec in &self.allow_executors {
                let name = Executor::parse(exec)?.as_str().to_owned();
                if !deduped.contains(&name) {
                    deduped.push(name);
                }
            }
            self.allow_executors = deduped;
        }
        ensure!(
            self.allow_executors.iter().any(|exec| exec == default_executor.as_str()),
            "--allow-executor must include the default --executor '{}'",
            default_executor.as_str()
        );

        if let Some(model) = &self.model {
            ensure!(
                !model.trim().is_empty() && !model.contains('\0'),
                "--model must be nonempty and cannot contain NUL"
            );
        }
        for pattern in &self.allow_models {
            ensure!(
                !pattern.trim().is_empty() && !pattern.contains('\0'),
                "--allow-model must be nonempty and cannot contain NUL"
            );
        }
        if self.allow_executors.iter().any(|exec| exec == Executor::Agy.as_str()) {
            ensure!(
                self.model.is_some() || !self.allow_models.is_empty() || self.allow_any_model,
                "executor 'agy' requires --model, --allow-model, or --allow-any-model"
            );
        }

        if let Some(effort) = &self.effort {
            default_executor.validate_effort(effort)?;
        }

        self.validate_write_config()?;
        Ok(())
    }

    pub(super) fn resolve_repo(&self, requested: Option<&Path>) -> Result<PathBuf> {
        let Some(requested) = requested else {
            return self.repo.clone().context("repo is required when server has no default --repo");
        };
        ensure!(
            !requested.as_os_str().is_empty() && !requested.as_os_str().as_encoded_bytes().contains(&0),
            "repo must be nonempty and cannot contain NUL"
        );
        ensure!(requested.is_absolute(), "repo must be an absolute directory path");
        let canonical = requested.canonicalize().with_context(|| format!("resolve repo {}", requested.display()))?;
        ensure!(canonical.is_dir(), "repo must be an existing directory");
        let authorized = self.repo.as_deref() == Some(canonical.as_path())
            || self.allow_roots.iter().any(|root| canonical.starts_with(root));
        ensure!(authorized, "repo is outside the server's configured --repo and --allow-root policy");
        Ok(canonical)
    }

    pub(super) fn resolve_route(
        &self,
        executor: Option<&str>,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<ResolvedRoute> {
        let executor = Executor::parse(executor.unwrap_or(&self.executor))?;
        ensure!(
            self.allow_executors.iter().any(|allowed| allowed == executor.as_str()),
            "executor '{}' is not permitted by the server's --allow-executor policy",
            executor.as_str()
        );

        let model = match model {
            Some(requested) => {
                ensure!(
                    !requested.trim().is_empty() && !requested.contains('\0'),
                    "model must be nonempty and cannot contain NUL"
                );
                ensure!(
                    self.is_model_allowed(requested),
                    "model {requested:?} is not permitted by the server's model policy"
                );
                Some(requested.to_owned())
            }
            None => self.model.clone(),
        };
        if executor == Executor::Agy {
            ensure!(model.is_some(), "executor 'agy' requires a model");
        }

        let effort = match effort {
            Some(requested) => {
                executor.validate_effort(requested)?;
                Some(requested.to_owned())
            }
            None if executor == Executor::Agy => None,
            None => match self.effort.as_deref() {
                Some(default_effort) => {
                    executor.validate_effort(default_effort)?;
                    Some(default_effort.to_owned())
                }
                None => None,
            },
        };

        Ok(ResolvedRoute { executor, model, effort })
    }

    fn is_model_allowed(&self, model: &str) -> bool {
        self.allow_any_model
            || self.model.as_deref() == Some(model)
            || self.allow_models.iter().any(|pattern| model_glob_match(pattern, model))
    }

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
        let view: WorkStatus = reply.decode()?;
        ensure!(view.goal == args.goal && view.repo == repo, CLI_PROTOCOL_ERROR);
        let assignment_matches = match &view.assignment {
            Value::Null => true,
            Value::Object(assignment) => {
                assignment.len() == 6
                    && ["task", "owner", "assigned_at"]
                        .iter()
                        .all(|key| assignment.get(*key).is_some_and(Value::is_string))
                    && assignment.get("link").is_some_and(|link| link.is_null() || link.is_object())
                    && assignment.get("link_status").is_some_and(|status| status.is_null() || status.is_string())
                    && assignment.get("ready_to_link_seconds").is_some_and(|age| age.is_null() || age.is_u64())
            }
            _ => false,
        };
        let runs_match = view.runs.iter().all(|run| {
            run.as_object().is_some_and(|fields| fields.len() == 10)
                && ["id", "name", "executor", "created_at"].iter().all(|key| run[*key].is_string())
                && run["attempt"].as_u64().is_some_and(|attempt| attempt > 0)
                && run["dispatch_confirmed"].is_boolean()
                && ["observation", "progress", "step", "previous_step"]
                    .iter()
                    .all(|key| run.get(key).is_some_and(|value| value.is_null() || value.is_object()))
        });
        let action_matches = view.next_action.as_object().is_some_and(|action| {
            action.len() == 2
                && action.get("kind").is_some_and(Value::is_string)
                && action.get("owner").is_some_and(|owner| owner.is_null() || owner.is_string())
        });
        ensure!(assignment_matches && runs_match && action_matches, CLI_PROTOCOL_ERROR);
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
        ensure!(run.id == id && run.repo == repo, CLI_PROTOCOL_ERROR);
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
                    ensure!(run.run.repo == repo, CLI_PROTOCOL_ERROR);
                    let observed_attempt = observed_attempt.context(CLI_OBSERVED_ATTEMPT_MISSING)?;
                    if run.name == name {
                        lookup.matches.push(ObservedRun { run: run.run, observation, observed_attempt, report: None });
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

fn model_glob_match(pattern: &str, value: &str) -> bool {
    let pat: Vec<char> = pattern.chars().collect();
    let val: Vec<char> = value.chars().collect();
    let (mut p, mut v) = (0usize, 0usize);
    let (mut star_p, mut star_v) = (None, 0usize);
    while v < val.len() {
        if p < pat.len() && (pat[p] == '?' || pat[p] == val[v]) {
            p += 1;
            v += 1;
        } else if p < pat.len() && pat[p] == '*' {
            star_p = Some(p);
            star_v = v;
            p += 1;
        } else if let Some(sp) = star_p {
            p = sp + 1;
            star_v += 1;
            v = star_v;
        } else {
            return false;
        }
    }
    while p < pat.len() && pat[p] == '*' {
        p += 1;
    }
    p == pat.len()
}

fn validate_label(field: &str, value: &str) -> Result<()> {
    ensure!(!value.trim().is_empty() && !value.contains('\0'), "{field} must be nonempty and cannot contain NUL");
    Ok(())
}

fn ids(runs: &[ObservedRun]) -> Vec<&str> {
    runs.iter().map(|entry| entry.run.id.as_str()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use std::{fs, os::unix::fs::PermissionsExt};
    use tempfile::TempDir;

    struct TestEnv {
        _dir: TempDir,
        root: PathBuf,
        herder: PathBuf,
        repo: PathBuf,
        check: PathBuf,
    }

    impl TestEnv {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap();
            let herder = root.join("herder");
            fs::write(&herder, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&herder, fs::Permissions::from_mode(0o755)).unwrap();
            let repo = root.join("repo");
            fs::create_dir(&repo).unwrap();
            let check = root.join("check");
            fs::write(&check, "#!/bin/sh\nexit 0\n").unwrap();
            fs::set_permissions(&check, fs::Permissions::from_mode(0o755)).unwrap();
            Self { _dir: dir, root, herder, repo, check }
        }

        fn parse(&self, extra: &[&str]) -> Result<Companion, clap::Error> {
            let mut argv = vec!["herder-mcp".to_owned(), "--herder".to_owned(), self.herder.display().to_string()];
            argv.extend(extra.iter().map(|arg| (*arg).to_owned()));
            Companion::try_parse_from(argv)
        }
    }

    #[test]
    fn cli_backward_compatibility_and_startup_validation() {
        let env = TestEnv::new();
        let repo = env.repo.display().to_string();
        let check = env.check.display().to_string();

        // v0.12.0 read-only flags still parse and validate cleanly.
        let mut v12 = env.parse(&["--repo", &repo, "--model", "gpt-5.4", "--effort", "high"]).unwrap();
        v12.validate().unwrap();
        assert_eq!(v12.repo.as_deref(), Some(env.repo.as_path()));
        assert_eq!(v12.executor, "codex");
        assert_eq!(v12.allow_executors, vec!["codex"]);
        assert_eq!(v12.model.as_deref(), Some("gpt-5.4"));
        assert_eq!(v12.effort.as_deref(), Some("high"));

        // v0.12.0 write-enabled flags still parse and validate cleanly.
        let mut v12_write = env
            .parse(&[
                "--repo",
                &repo,
                "--model",
                "gpt-5.4",
                "--effort",
                "high",
                "--write-check",
                &check,
                "--write-path",
                "src",
            ])
            .unwrap();
        v12_write.validate().unwrap();
        assert_eq!(v12_write.write_check.as_deref(), Some(env.check.as_path()));

        // Neither --repo nor --allow-root is rejected at CLI parse time.
        assert!(env.parse(&[]).is_err());

        // --allow-root without --repo is valid and deduplicates canonical roots.
        let mut roots_only = env.parse(&["--allow-root", &repo, "--allow-root", &repo]).unwrap();
        roots_only.validate().unwrap();
        assert!(roots_only.repo.is_none());
        assert_eq!(roots_only.allow_roots, vec![env.repo.clone()]);

        // --write-check without --repo (only --allow-root) is rejected by clap.
        assert!(env.parse(&["--allow-root", &repo, "--write-check", &check, "--write-path", "src"]).is_err());

        // --write-check when codex is not allowed is rejected by validate.
        let mut vibe_write = env
            .parse(&["--repo", &repo, "--executor", "vibe", "--write-check", &check, "--write-path", "src"])
            .unwrap();
        assert!(vibe_write.validate().unwrap_err().to_string().contains("codex"));

        // --allow-executor must include default --executor.
        let mut missing_default =
            env.parse(&["--repo", &repo, "--executor", "vibe", "--allow-executor", "codex"]).unwrap();
        assert!(missing_default.validate().unwrap_err().to_string().contains("--allow-executor must include"));

        // agy requires a model policy (--model, --allow-model, or --allow-any-model).
        let mut agy_no_model = env.parse(&["--repo", &repo, "--executor", "agy"]).unwrap();
        assert!(agy_no_model.validate().unwrap_err().to_string().contains("agy"));

        let mut codex_with_agy_no_model = env
            .parse(&["--repo", &repo, "--executor", "codex", "--allow-executor", "codex", "--allow-executor", "agy"])
            .unwrap();
        assert!(codex_with_agy_no_model.validate().unwrap_err().to_string().contains("agy"));

        let mut agy_with_glob =
            env.parse(&["--repo", &repo, "--executor", "agy", "--allow-model", "gemini-*"]).unwrap();
        agy_with_glob.validate().unwrap();

        // Invalid startup executor + effort combinations are rejected.
        for (exec, effort, extra) in [
            ("codex", "off", &[][..]),
            ("claude", "off", &[][..]),
            ("vibe", "ultra", &[][..]),
            ("agy", "high", &["--model", "gemini-4-neon-high"][..]),
        ] {
            let mut flags = vec!["--repo", &repo, "--executor", exec, "--effort", effort];
            flags.extend_from_slice(extra);
            let mut invalid = env.parse(&flags).unwrap();
            assert!(invalid.validate().is_err(), "expected startup rejection for {exec}+{effort}");
        }

        // Vibe allows --effort off at startup.
        let mut vibe_off = env.parse(&["--repo", &repo, "--executor", "vibe", "--effort", "off"]).unwrap();
        vibe_off.validate().unwrap();

        // Non-directory --allow-root is rejected.
        let mut file_root = env.parse(&["--allow-root", &check]).unwrap();
        assert!(file_root.validate().unwrap_err().to_string().contains("must be a directory"));
    }

    #[test]
    fn resolve_repo_enforces_component_boundaries_and_symlinks() {
        let env = TestEnv::new();
        let proj = env.root.join("proj");
        let subrepo = proj.join("subrepo");
        let sibling_evil = env.root.join("proj-evil");
        let file_inside = proj.join("README.md");
        fs::create_dir_all(&subrepo).unwrap();
        fs::create_dir(&sibling_evil).unwrap();
        fs::write(&file_inside, "hello").unwrap();
        let escape_link = proj.join("escape");
        std::os::unix::fs::symlink(&sibling_evil, &escape_link).unwrap();

        let proj_str = proj.display().to_string();
        let mut server = env.parse(&["--allow-root", &proj_str]).unwrap();
        server.validate().unwrap();

        // Omitting repo fails when no default --repo is set.
        assert!(server.resolve_repo(None).unwrap_err().to_string().contains("repo is required"));

        // Exact allow_root and nested directory are permitted.
        assert_eq!(server.resolve_repo(Some(&proj)).unwrap(), proj);
        assert_eq!(server.resolve_repo(Some(&subrepo)).unwrap(), subrepo);

        // Sibling prefix attack, traversal, symlink escape, relative path, and file are rejected.
        assert!(server.resolve_repo(Some(&sibling_evil)).is_err());
        assert!(server.resolve_repo(Some(&proj.join("../proj-evil"))).is_err());
        assert!(server.resolve_repo(Some(&escape_link)).is_err());
        assert!(server.resolve_repo(Some(Path::new("relative/dir"))).is_err());
        assert!(server.resolve_repo(Some(&file_inside)).is_err());

        // Single --repo allows exact equality only (not subdirectories) when --allow-root is absent.
        let mut pinned = env.parse(&["--repo", &proj_str]).unwrap();
        pinned.validate().unwrap();
        assert_eq!(pinned.resolve_repo(None).unwrap(), proj);
        assert_eq!(pinned.resolve_repo(Some(&proj)).unwrap(), proj);
        assert!(pinned.resolve_repo(Some(&subrepo)).is_err());
    }

    #[test]
    fn resolve_route_enforces_executors_models_and_efforts() {
        let env = TestEnv::new();
        let repo = env.repo.display().to_string();
        let mut server = env
            .parse(&[
                "--repo",
                &repo,
                "--executor",
                "codex",
                "--allow-executor",
                "codex",
                "--allow-executor",
                "vibe",
                "--allow-executor",
                "agy",
                "--model",
                "gpt-5.4",
                "--allow-model",
                "mistral-*",
                "--allow-model",
                "gemini-?-*-high",
                "--effort",
                "high",
            ])
            .unwrap();
        server.validate().unwrap();

        // Default route resolves cleanly.
        assert_eq!(
            server.resolve_route(None, None, None).unwrap(),
            ResolvedRoute { executor: Executor::Codex, model: Some("gpt-5.4".into()), effort: Some("high".into()) }
        );

        // Disallowed executor and unknown executor rejected.
        assert!(server.resolve_route(Some("claude"), None, None).is_err());
        assert!(server.resolve_route(Some("unknown"), None, None).is_err());

        // Model policy: default model and globs allowed; others rejected.
        assert_eq!(
            server.resolve_route(Some("vibe"), Some("mistral-large-4-0"), Some("off")).unwrap().effort,
            Some("off".into())
        );
        assert_eq!(
            server.resolve_route(Some("agy"), Some("gemini-4-neon-high"), None).unwrap(),
            ResolvedRoute { executor: Executor::Agy, model: Some("gemini-4-neon-high".into()), effort: None }
        );
        assert!(server.resolve_route(Some("vibe"), Some("claude-opus"), None).is_err());
        assert!(server.resolve_route(Some("codex"), Some(""), None).is_err());

        // Effort compatibility per executor.
        for level in ["low", "medium", "high", "xhigh", "max", "ultra"] {
            assert!(server.resolve_route(Some("codex"), None, Some(level)).is_ok(), "codex+{level}");
        }
        assert!(server.resolve_route(Some("codex"), None, Some("off")).is_err());

        for level in ["off", "low", "medium", "high", "xhigh", "max"] {
            assert!(server.resolve_route(Some("vibe"), Some("mistral-large"), Some(level)).is_ok(), "vibe+{level}");
        }
        assert!(server.resolve_route(Some("vibe"), Some("mistral-large"), Some("ultra")).is_err());

        for level in ["off", "low", "high"] {
            assert!(server.resolve_route(Some("agy"), Some("gemini-4-neon-high"), Some(level)).is_err(), "agy+{level}");
        }

        // Agy rejects missing model when server has no default --model.
        let mut no_default_model =
            env.parse(&["--repo", &repo, "--executor", "agy", "--allow-model", "gemini-*"]).unwrap();
        no_default_model.validate().unwrap();
        assert!(no_default_model.resolve_route(Some("agy"), None, None).is_err());
        assert!(no_default_model.resolve_route(Some("agy"), Some("gemini-4-neon-high"), None).is_ok());

        // Claude effort compatibility (low..ultra allowed, off rejected).
        let mut claude_server = env.parse(&["--repo", &repo, "--executor", "claude", "--allow-any-model"]).unwrap();
        claude_server.validate().unwrap();
        for level in ["low", "medium", "high", "xhigh", "max", "ultra"] {
            assert!(claude_server.resolve_route(Some("claude"), Some("claude-opus-4-6"), Some(level)).is_ok());
        }
        assert!(claude_server.resolve_route(Some("claude"), Some("claude-opus-4-6"), Some("off")).is_err());
    }

    #[test]
    fn model_glob_matching_handles_exact_and_wildcards() {
        assert!(model_glob_match("gpt-5.4", "gpt-5.4"));
        assert!(!model_glob_match("gpt-5.4", "gpt-5.4-mini"));
        assert!(model_glob_match("gpt-5*", "gpt-5"));
        assert!(model_glob_match("gpt-5*", "gpt-5.4-mini"));
        assert!(model_glob_match("*-high", "gemini-4-neon-high"));
        assert!(!model_glob_match("*-high", "gemini-4-neon-low"));
        assert!(model_glob_match("vertex_ai/*", "vertex_ai/gemini-4-neon"));
        assert!(model_glob_match("ollama:*", "ollama:qwen3"));
        assert!(model_glob_match("gpt-5.?", "gpt-5.4"));
        assert!(!model_glob_match("gpt-5.?", "gpt-5.40"));
        assert!(model_glob_match("*opus*", "claude-opus-4-6"));
        assert!(!model_glob_match("*a*a*a*a*b", "aaaaaaaaaaaaaaaaaaaaaaaaac"));
    }
}
