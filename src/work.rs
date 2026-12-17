mod record;
mod view;

use crate::{
    output::Output,
    runs,
    store::{self, LockedRun, ScopedNotFound, Store},
};
use anyhow::{Result, ensure};
use clap::{Args, Subcommand};
use record::{Assignment, Block, Coordinator, Edit, Link, STEP_FILE, Step, StepKind};
use serde::Serialize;
use std::{
    num::NonZeroU32,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

#[derive(Args)]
pub(crate) struct Goal {
    /// Exact goal string used at dispatch
    goal: String,
    /// Checkout recorded for this goal and its runs
    #[arg(long)]
    repo: PathBuf,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Show the next assignment and matching worker attempts
    Show(Goal),
    /// Declare the next task and its owner
    Assign {
        #[command(flatten)]
        scope: Goal,
        #[arg(long)]
        task: String,
        #[arg(long)]
        owner: String,
        /// Revision from work show (0 starts an unassigned goal)
        #[arg(long, default_value_t = 0)]
        revision: u64,
    },
    /// Clear the declaration for a completed or cancelled assignment
    Clear {
        #[command(flatten)]
        scope: Goal,
        /// Revision from work show
        #[arg(long)]
        revision: u64,
    },
    /// Link the declared assignment to an exact Herder attempt
    Link {
        #[command(flatten)]
        scope: Goal,
        /// Revision from work show
        #[arg(long)]
        revision: u64,
        /// Exact Herder run ID
        #[arg(long)]
        run: String,
        #[arg(long)]
        attempt: NonZeroU32,
    },
    /// Declare a current step or blocker for one worker attempt
    #[command(group(clap::ArgGroup::new("update").args(["step", "blocked"]).required(true)))]
    Update {
        /// Exact Herder run ID
        run: String,
        #[arg(long)]
        repo: PathBuf,
        #[arg(long)]
        attempt: NonZeroU32,
        #[arg(long)]
        actor: String,
        #[arg(long)]
        step: Option<String>,
        #[arg(long)]
        blocked: Option<String>,
        /// Who or what needs to act to unblock the worker
        #[arg(long, requires = "blocked")]
        needs: Option<String>,
    },
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Response {
    Show(view::View),
    Assignment(Coordinator),
    Step(Step),
}

impl Goal {
    fn resolve(&self, store: &Store) -> Result<(PathBuf, PathBuf)> {
        nonblank("goal", &self.goal)?;
        let repo = store::directory(&self.repo)?;
        ensure!(repo.to_str().is_some(), "checkout path must be valid UTF-8");
        let path = record::assignment_path(store, &repo, &self.goal);
        Ok((repo, path))
    }
}

pub(crate) fn handle(store: &Store, command: Command) -> Result<(Output, i32)> {
    let response = match command {
        Command::Show(scope) => {
            let (repo, path) = scope.resolve(store)?;
            Response::Show(view::show(store, repo, scope.goal, record::read(&path)?)?)
        }
        Command::Assign { scope, task, owner, revision } => {
            let (_, path) = scope.resolve(store)?;
            nonblank("task", &task)?;
            nonblank("owner", &owner)?;
            let assignment = Assignment { task, owner, assigned_at: store::timestamp(), link: None };
            Response::Assignment(record::change_assignment(&path, revision, Edit::Assign(assignment))?)
        }
        Command::Clear { scope, revision } => {
            let (_, path) = scope.resolve(store)?;
            Response::Assignment(record::change_assignment(&path, revision, Edit::Clear)?)
        }
        Command::Link { scope, revision, run, attempt } => {
            let (repo, path) = scope.resolve(store)?;
            // Keep the attempt stable through publication of the link.
            let (_locked, run) = lock_attempt(store, &repo, &run, attempt, Some(&scope.goal))?;
            let link = Link { run_id: run.id, attempt, linked_at: store::timestamp() };
            Response::Assignment(record::change_assignment(&path, revision, Edit::Link(link))?)
        }
        Command::Update { run, repo, attempt, actor, step, blocked, needs } => {
            nonblank("actor", &actor)?;
            let (kind, text) = match (step, blocked) {
                (Some(step), _) => (StepKind::Step, step),
                (_, Some(blocked)) => (StepKind::Blocked, blocked),
                _ => unreachable!("clap requires --step or --blocked"),
            };
            nonblank("step or blocker", &text)?;
            if let Some(needs) = &needs {
                nonblank("needs", needs)?;
            }
            let repo = store::directory(&repo)?;
            let (locked, mut run) = lock_attempt(store, &repo, &run, attempt, None)?;
            if run.launch.native().is_none() {
                runs::observe_snapshot(&mut run, &locked.dir, Instant::now() + Duration::from_secs(2));
            }
            ensure!(run.launch.native().is_some(), "worker attempt is not yet confirmed; run herder status first");
            let path = locked.dir.join(STEP_FILE);
            let updated_at = store::timestamp();
            let mut block = record::read::<Step>(&path)?
                .filter(|previous| previous.attempt == attempt)
                .and_then(|previous| previous.block);
            match (kind, &mut block) {
                (StepKind::Blocked, Some(block)) if block.ended_at.is_none() => {}
                (StepKind::Blocked, _) => block = Some(Block { started_at: updated_at.clone(), ended_at: None }),
                (StepKind::Step, Some(block)) if block.ended_at.is_none() => block.ended_at = Some(updated_at.clone()),
                (StepKind::Step, _) => {}
            }
            let step = Step { attempt, actor, kind, text, updated_at, needs, block };
            store::atomic(&path, &serde_json::to_vec_pretty(&step)?)?;
            Response::Step(step)
        }
    };
    Ok((Output::Work(response), 0))
}

fn lock_attempt(
    store: &Store,
    repo: &Path,
    run: &str,
    attempt: NonZeroU32,
    goal: Option<&str>,
) -> Result<(LockedRun, crate::domain::Run)> {
    let id = store.observation_id(run, true)?;
    let in_scope = |run: &crate::domain::Run| {
        run.matches_repo(repo)
            && run
                .goal
                .as_deref()
                .is_some_and(|recorded| !recorded.trim().is_empty() && goal.is_none_or(|goal| goal == recorded))
    };
    let preview = store.load_in_repo(&id, repo)?;
    ensure!(in_scope(&preview), ScopedNotFound);
    let locked = store.lock(&id)?;
    let run = locked.load()?;
    ensure!(in_scope(&run), ScopedNotFound);
    let current = run.launch_attempt();
    ensure!(current == attempt, "attempt conflict: expected {attempt}, current attempt is {current}");
    Ok((locked, run))
}

fn nonblank(field: &str, value: &str) -> Result<()> {
    ensure!(!value.trim().is_empty(), "{field} must not be blank");
    Ok(())
}
