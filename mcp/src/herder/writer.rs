use super::{
    CLI_PROTOCOL_ERROR, Companion, Executor, WorkerState,
    checkout::{CheckoutMismatch, matches_checkout_root},
    dispatch::brief_value,
};
use crate::ImplementArgs;
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    ffi::OsStr,
    num::NonZeroU32,
    os::unix::fs::PermissionsExt,
    path::{Component, Path},
};

impl Companion {
    pub fn validate_write_config(&mut self) -> Result<()> {
        if let Some(check) = &mut self.write_check {
            let repo = self.repo.as_ref().context("--write-check requires --repo")?;
            ensure!(!self.write_paths.is_empty(), "--write-check requires at least one --write-path");
            ensure!(
                self.allow_executors.iter().any(|exec| exec == Executor::Codex.as_str()),
                "--write-check requires 'codex' to be an allowed executor"
            );
            ensure!(check.is_absolute(), "--write-check must be an absolute executable path");
            *check = check.canonicalize().context("resolve --write-check")?;
            let metadata = check.metadata().context("read --write-check metadata")?;
            ensure!(
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0 && !check.starts_with(repo),
                "--write-check must be an executable file outside the configured checkout"
            );
            ensure!(
                self.write_paths.iter().all(|path| relative_path(path)),
                "--write-path must be a relative path within the checkout"
            );
        } else {
            ensure!(self.write_paths.is_empty(), "--write-path requires --write-check");
        }
        Ok(())
    }

    pub fn start_implementation(&self, args: ImplementArgs) -> Result<Value> {
        let check = self.write_check.as_ref().context("Implementation is disabled for this server")?;
        let repo = self.repo.as_ref().context("Implementation requires a configured --repo")?;
        let requested_executor = args.executor.as_deref().unwrap_or(Executor::Codex.as_str());
        ensure!(
            requested_executor == Executor::Codex.as_str(),
            "guarded implementation requires executor 'codex' while Herder's --accept-with requires Codex"
        );
        let route = self.resolve_route(Some(requested_executor), args.model.as_deref(), args.effort.as_deref())?;
        let expected = &args.expected_checkout;
        if !matches_checkout_root(repo, &expected.repo)? {
            return Ok(CheckoutMismatch::Root.response());
        }
        ensure!(
            matches!(expected.head.len(), 40 | 64) && expected.head.bytes().all(|b| b.is_ascii_hexdigit()),
            "expected_checkout.head must be a full Git commit ID"
        );
        ensure!(!args.task.trim().is_empty(), "task must be nonempty");
        ensure!(!args.acceptance_criteria.trim().is_empty(), "acceptance_criteria must be nonempty");
        ensure!(
            !args.paths.is_empty()
                && args.paths.iter().all(|path| {
                    relative_path(path) && self.write_paths.iter().any(|allowed| path.starts_with(allowed))
                }),
            "paths must be nonempty and within the host's configured write prefixes"
        );

        let paths: Vec<_> = args.paths.iter().map(|path| format!("--path={}", path.display())).collect();
        let mut flags = vec![
            "--mode=direct".as_ref(),
            "--accept-with".as_ref(),
            check.as_os_str(),
            "--expected-head".as_ref(),
            expected.head.as_ref(),
        ];
        flags.extend(paths.iter().map(OsStr::new));
        self.launch_worker(
            repo,
            &route,
            (&args.goal, &args.name),
            &implementation_brief(&args),
            Some(&args.request_id),
            &flags,
        )
    }

    pub fn verify_implementation(&self, id: &str) -> Result<Value> {
        let check = self.write_check.as_ref().context("Implementation verification is disabled for this server")?;
        let repo = self.repo.as_ref().context("Implementation verification requires a configured --repo")?;
        let paths: Vec<_> = self.write_paths.iter().map(|path| format!("--path={}", path.display())).collect();
        let mut flags = vec!["--accept-with".as_ref(), check.as_os_str()];
        flags.extend(paths.iter().map(OsStr::new));
        let reply = self.observe_exact_run(repo, "verify", id, &flags)?;
        if reply.data["outcome"] == "not_eligible" {
            return Ok(json!({
                "outcome": "not_eligible", "run_id": id, "attempt": null, "state": null,
                "message": "This run is not eligible for this server's configured verification policy",
                "scope": null, "host_check": null, "verdict": null,
            }));
        }
        let Verification { run_id, attempt, state, outcome } = reply.decode()?;
        ensure!(run_id == id, CLI_PROTOCOL_ERROR);
        let mut result = json!({
            "run_id": run_id, "attempt": attempt, "state": state, "scope": null, "host_check": null, "verdict": null,
        });
        let (outcome, message) = match outcome {
            VerificationOutcome::Pending => {
                ("pending", Some("Verification is pending. Check the run's status before trying again".into()))
            }
            VerificationOutcome::Superseded { message } => {
                let mut reason = message.chars();
                let first = reason.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
                ("superseded", Some(format!("{first}{}. Check status before verifying again", reason.as_str())))
            }
            VerificationOutcome::Unverified => (
                "unverified",
                Some("This run has no accepted completion evidence to verify. Inspect status and report".into()),
            ),
            VerificationOutcome::Verified { scope, host_check, verdict, verified_at } => {
                let message = matches!(verdict, Verdict::Fail).then(|| {
                    let reason = match host_check.as_ref().map(|check| check.exit_code) {
                        None => "The initial Git path audit failed, so Herder skipped the host check".into(),
                        Some(Some(0)) => "The Git path audit failed after the host check passed".into(),
                        Some(Some(code)) => format!("The host check exited with status {code}"),
                        Some(None) => "The host check did not return an exit status".into(),
                    };
                    format!(
                        "{reason}. For details, run `herder status {id} --json` locally using the Herder executable shown by checkout and the same Herder state directory"
                    )
                });
                result["scope"] = scope.projection();
                result["host_check"] = json!(host_check.map(Check::projection));
                result["verdict"] = json!(verdict);
                result["verified_at"] = json!(verified_at);
                ("verified", message)
            }
        };
        result["outcome"] = json!(outcome);
        result["message"] = json!(message);
        Ok(result)
    }
}

fn relative_path(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && !path.as_os_str().as_encoded_bytes().contains(&0)
        && path.components().all(|component| matches!(component, Component::Normal(_)))
}

fn implementation_brief(args: &ImplementArgs) -> String {
    let task = brief_value(json!(args.task));
    let paths = brief_value(json!(args.paths));
    let constraints = brief_value(json!(args.constraints));
    let acceptance = brief_value(json!(args.acceptance_criteria));
    format!(
        "<task>\nImplement the task in the configured checkout. Interpret the following JSON string as the task.\n{task}\n</task>\n\
         <workstream_contract>\nOwn the requested change and its verification in this worktree.\n</workstream_contract>\n\
         <implementation_authority>\nMake the scoped changes needed to meet the acceptance criteria.\n</implementation_authority>\n\
         <action_safety>\nAuthorized paths, relative to the repository, are listed in this JSON array.\n{paths}\n\
         Keep changes in the worktree. Do not commit, push, delegate, or change external systems.\n\
         The following JSON value describes additional limits (null if none).\n{constraints}\n</action_safety>\n\
         <default_follow_through_policy>\nComplete the requested change within scope, or report the concrete blocker.\n</default_follow_through_policy>\n\
         <verification_loop>\nRun the relevant repository checks and report their results. The host checks scope and acceptance independently.\n</verification_loop>\n\
         <economy_contract>\nRejected alternative: a parallel implementation of existing behavior. Reuse the existing surface and state owner when they can represent the requested behavior. If a new public surface is needed, identify the existing home considered and why it cannot serve the task.\n</economy_contract>\n\
         <structured_output_contract>\nSummarize the changes, checks, and any unfinished work.\n\
         Interpret the following JSON string as the acceptance criteria.\n{acceptance}\n</structured_output_contract>\n"
    )
}

#[derive(Deserialize)]
struct Verification {
    run_id: String,
    attempt: NonZeroU32,
    state: WorkerState,
    #[serde(flatten)]
    outcome: VerificationOutcome,
}

#[derive(Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
enum VerificationOutcome {
    Pending,
    Superseded { message: String },
    Unverified,
    Verified { scope: Check, host_check: Option<Check>, verdict: Verdict, verified_at: String },
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Pass,
    Fail,
}

#[derive(Deserialize)]
struct Check {
    exit_code: Option<i32>,
}

impl Check {
    fn projection(self) -> Value {
        let status = match self.exit_code {
            Some(0) => "passed",
            Some(_) => "failed",
            None => "unavailable",
        };
        json!({"status": status, "exit_code": self.exit_code})
    }
}
