use super::{
    CLI_PROTOCOL_ERROR, Companion, Envelope, INCOMPLETE_LOOKUP, ResolvedRoute,
    checkout::{CheckoutMismatch, matches_checkout_root},
    ids, validate_label,
};
use crate::DelegateArgs;
use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{ffi::OsStr, io::Write, path::Path};

impl Companion {
    pub fn start_review(&self, args: DelegateArgs) -> Result<Value> {
        let repo = self.resolve_repo(args.repo.as_deref())?;
        let route = self.resolve_route(args.executor.as_deref(), args.model.as_deref(), args.effort.as_deref())?;
        ensure!(!args.task.trim().is_empty(), "task must be nonempty");
        ensure!(!args.acceptance_criteria.trim().is_empty(), "acceptance_criteria must be nonempty");
        let mut flags = vec![OsStr::new("--mode=review")];
        if let Some(expected) = &args.expected_checkout {
            let mismatch = if args.request_id.is_some() {
                // The CLI checks branch and HEAD only after looking for an identical replay.
                (!matches_checkout_root(&repo, &expected.repo)?).then_some(CheckoutMismatch::Root)
            } else {
                self.checkout_mismatch(&repo, expected)
                    .context("Review was not dispatched because checkout inspection failed")?
            };
            if let Some(reason) = mismatch {
                return Ok(reason.response());
            }
            if let Some(head) = &expected.head {
                flags.extend_from_slice(&["--expected-head".as_ref(), head.as_ref()]);
            }
            if let Some(branch) = &expected.branch {
                flags.extend_from_slice(&["--expected-branch".as_ref(), branch.as_ref()]);
            }
        }
        if args.request_id.is_none() {
            let existing =
                self.lookup(&repo, &args.goal, &args.name).context("review was not dispatched; name lookup failed")?;
            if !existing.matches.is_empty() {
                return Ok(json!({ "outcome": "name_in_use", "run_ids": ids(&existing.matches) }));
            }
            ensure!(!existing.incomplete, "Review was not dispatched because name lookup failed. {INCOMPLETE_LOOKUP}");
        }
        self.launch_worker(
            &repo,
            &route,
            (&args.goal, &args.name),
            &review_brief(&args),
            args.request_id.as_deref(),
            &flags,
        )
    }

    pub(super) fn launch_worker(
        &self,
        repo: &Path,
        route: &ResolvedRoute,
        (goal, name): (&str, &str),
        brief: &str,
        request_id: Option<&str>,
        dispatch_args: &[&OsStr],
    ) -> Result<Value> {
        validate_label("goal", goal)?;
        validate_label("name", name)?;
        ensure!(request_id.is_none_or(|id| !id.contains('\0')), "request_id cannot contain NUL");
        let temp_dir = std::env::temp_dir().canonicalize().context("resolve the temporary directory")?;
        ensure!(!temp_dir.starts_with(repo), "set TMPDIR to a directory outside the configured checkout");
        let mut file = tempfile::NamedTempFile::new_in(temp_dir).context("create a private worker brief")?;
        file.write_all(brief.as_bytes()).context("write the worker brief")?;

        let executor = format!("--executor={}", route.executor.as_str());
        let model = route.model.as_deref().map(|value| format!("--model={value}"));
        let effort = route.effort.as_deref().map(|value| format!("--effort={value}"));
        let goal = format!("--goal={goal}");
        let name = format!("--name={name}");
        let request = request_id.map(|id| format!("--request-id={id}"));
        let mut cli_args = vec![
            "dispatch".as_ref(),
            executor.as_ref(),
            "--repo".as_ref(),
            repo.as_os_str(),
            "--brief".as_ref(),
            file.path().as_os_str(),
        ];
        if let Some(model) = &model {
            cli_args.push(model.as_ref());
        }
        if let Some(effort) = &effort {
            cli_args.push(effort.as_ref());
        }
        cli_args.extend_from_slice(&[goal.as_ref(), name.as_ref()]);
        cli_args.extend_from_slice(dispatch_args);
        if let Some(request) = &request {
            cli_args.push(request.as_ref());
        }
        let recovery = if request_id.is_some() {
            "Herder dispatch reply is uncertain. Use status or replay the identical request with the original request_id"
        } else {
            "Herder dispatch reply is uncertain. Use status with the original goal and name and do not repeat the launch"
        };
        let reply = self.cli(repo, &cli_args).context(recovery)?;
        // The three outcomes that describe a dispatch attempt rather than a refusal share one shape.
        let recorded = |run_id: Option<String>, outcome: &str, error: Option<&str>| {
            json!({
                "outcome": outcome, "run_id": run_id, "repo": repo,
                "executor": route.executor.as_str(), "model": route.model, "effort": route.effort, "error": error,
            })
        };
        Ok(match reply.dispatch_outcome(recovery)? {
            DispatchOutcome::Refused(denial) => match denial {
                Denial::CheckoutBusy { run_id } => {
                    let error = if run_id.is_some() {
                        "Another guarded work order owns this checkout. Check its status and verify it once it finishes"
                    } else {
                        "This checkout has an unresolved guarded work order. Inspect the checkout with the Herder CLI"
                    };
                    json!({ "outcome": "checkout_busy", "run_id": null, "owner_run_id": run_id, "error": error })
                }
                Denial::CheckoutMismatch { reason } => {
                    let mut result = reason.response();
                    result["executor"] = json!(route.executor.as_str());
                    result["model"] = json!(route.model);
                    result["effort"] = json!(route.effort);
                    result
                }
                Denial::IsolatedRepo { executor, matched } => {
                    let remedy = if executor == "claude" {
                        "list the designated gateway in the config's claudeGateways or use vibe or codex"
                    } else {
                        "use vibe or codex"
                    };
                    json!({
                        "outcome": "isolated_repo",
                        "run_id": null,
                        "repo": repo,
                        "executor": executor,
                        "model": route.model,
                        "effort": route.effort,
                        "matched": matched,
                        "error": format!(
                            "Executor {executor} is not allowed for this checkout: it matches {matched}; {remedy}"
                        ),
                    })
                }
                Denial::RequestConflict => recorded(
                    None,
                    "request_conflict",
                    Some("This request_id is already used for different dispatch contents"),
                ),
            },
            DispatchOutcome::Run { run_id, outcome, error } => recorded(run_id, outcome.as_str(), error.as_deref()),
        })
    }
}

/// What one dispatch reply means. The CLI's reply decides exactly one of these, so no arm has to
/// re-read raw JSON in case order.
enum DispatchOutcome {
    /// The dispatch did not record a run; the denial itself names what refused it.
    Refused(Denial),
    Run {
        run_id: Option<String>,
        outcome: RunOutcome,
        error: Option<String>,
    },
}

enum RunOutcome {
    Replayed,
    Recorded(LaunchPhase),
    LaunchFailed,
    Rejected,
    Uncertain,
}

impl RunOutcome {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Replayed => "replayed",
            Self::Recorded(phase) => phase.as_str(),
            Self::LaunchFailed => "launch_failed",
            Self::Rejected => "rejected",
            Self::Uncertain => "uncertain",
        }
    }
}

/// How far a recorded run's launch got, as the CLI reports it under `run.launch.state`.
#[derive(Default, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LaunchPhase {
    Launched,
    Starting,
    /// Any state that already owns a published record, such as a pending resume, and the state
    /// an older CLI omits.
    #[default]
    #[serde(other)]
    Recorded,
}

impl LaunchPhase {
    fn as_str(&self) -> &'static str {
        match self {
            Self::Launched => "launched",
            Self::Starting => "starting",
            Self::Recorded => "recorded",
        }
    }
}

/// The dispatch reply `data`, parsed once: every outcome the CLI can report has one shape here,
/// and an unrecognised one fails closed instead of being coerced by arm order.
#[derive(Deserialize)]
#[serde(untagged)]
enum DispatchData {
    Denied(Denial),
    Run {
        run_id: String,
        #[serde(default)]
        outcome: Option<RecordedOutcome>,
        #[serde(default)]
        launch_error: Option<String>,
        #[serde(default)]
        run: Option<PublishedRun>,
    },
    /// A refusal the CLI reports as a bare message, with no outcome tag to classify.
    Message {
        message: String,
    },
    Absent,
}

#[derive(Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum Denial {
    CheckoutBusy {
        #[serde(default)]
        run_id: Option<String>,
    },
    CheckoutMismatch {
        reason: CheckoutMismatch,
    },
    IsolatedRepo {
        executor: String,
        matched: String,
    },
    RequestConflict,
}

/// `replayed` is the only outcome carried beside a run id: any other value would describe a state
/// this classification has no branch for.
#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum RecordedOutcome {
    Replayed,
}

#[derive(Deserialize)]
struct PublishedRun {
    launch: LaunchState,
}

#[derive(Deserialize)]
struct LaunchState {
    #[serde(default)]
    state: Option<LaunchPhase>,
}

impl Envelope {
    fn dispatch_outcome(&self, recovery: &str) -> Result<DispatchOutcome> {
        let data: DispatchData = serde_json::from_value(self.data.clone()).map_err(|_| CLI_PROTOCOL_ERROR)?;
        Ok(match (self.ok, data) {
            // A refused dispatch names its refusal and carries no published run.
            (false, DispatchData::Denied(denial)) => DispatchOutcome::Refused(denial),
            // A successful reply that still reports a refusal contradicts itself.
            (true, DispatchData::Denied(_)) => bail!(CLI_PROTOCOL_ERROR),
            (true, DispatchData::Run { run_id, outcome: Some(RecordedOutcome::Replayed), .. }) => {
                DispatchOutcome::Run { run_id: Some(run_id), outcome: RunOutcome::Replayed, error: None }
            }
            (true, DispatchData::Run { run_id, run, .. }) => {
                let phase = run.and_then(|run| run.launch.state).unwrap_or_default();
                DispatchOutcome::Run { run_id: Some(run_id), outcome: RunOutcome::Recorded(phase), error: None }
            }
            (false, DispatchData::Run { run_id, launch_error, .. }) => DispatchOutcome::Run {
                run_id: Some(run_id),
                outcome: RunOutcome::LaunchFailed,
                error: Some(launch_error.unwrap_or_else(|| self.diagnostic().to_owned())),
            },
            (false, DispatchData::Message { message }) => {
                DispatchOutcome::Run { run_id: None, outcome: RunOutcome::Rejected, error: Some(message) }
            }
            (true, DispatchData::Message { .. }) => bail!(CLI_PROTOCOL_ERROR),
            (false, DispatchData::Absent) => DispatchOutcome::Run {
                run_id: None,
                outcome: RunOutcome::Rejected,
                error: Some(self.diagnostic().to_owned()),
            },
            (true, DispatchData::Absent) => {
                DispatchOutcome::Run { run_id: None, outcome: RunOutcome::Uncertain, error: Some(recovery.to_owned()) }
            }
        })
    }
}

fn review_brief(args: &DelegateArgs) -> String {
    let task = brief_value(json!(args.task));
    let constraints = brief_value(json!(args.constraints));
    let acceptance = brief_value(json!(args.acceptance_criteria));
    format!(
        "<task>\nReview the configured checkout. Interpret the following JSON string as the review request.\n{task}\n</task>\n\
         <action_safety>\nStay read-only. Do not edit files, commit, push, delegate, or change external systems.\n\
         The following JSON value describes additional limits (null if none).\n{constraints}\n</action_safety>\n\
         <default_follow_through_policy>\nInspect the relevant implementation and evidence within scope. Report any limits on verification.\n</default_follow_through_policy>\n\
         <structured_output_contract>\nReturn findings with source or test evidence, or state that none were found.\n\
         Interpret the following JSON string as the acceptance criteria.\n{acceptance}\n</structured_output_contract>\n"
    )
}

pub(super) fn brief_value(value: Value) -> String {
    // Escaping `<` keeps the caller's JSON inside its brief section.
    value.to_string().replace('<', "\\u003c")
}
