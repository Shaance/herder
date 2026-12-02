mod print;

use super::record::{self, Assignment, Coordinator, STEP_FILE, Step, StepKind};
use crate::{
    domain::{Executor, Launch, Run, State, UnknownCause},
    progress::{self, Progress},
    runs,
    store::Store,
};
use anyhow::Result;
use serde::Serialize;
use std::{
    num::NonZeroU32,
    path::PathBuf,
    time::{Duration, Instant, SystemTime},
};
use time::{OffsetDateTime, format_description::well_known::Rfc3339};

#[derive(Serialize)]
pub(crate) struct View {
    goal: String,
    repo: PathBuf,
    revision: u64,
    assignment: Option<AssignmentView>,
    runs: Vec<AttemptView>,
    history: History,
    incomplete: bool,
    next_action: NextAction,
}

#[derive(Default, Serialize)]
struct History {
    terminal: usize,
    uninspected: usize,
}

#[derive(Serialize)]
struct NextAction {
    kind: ActionKind,
    owner: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum ActionKind {
    Assign,
    Dispatch,
    Confirm,
    Inspect,
    Reconcile,
    Unblock,
    #[serde(rename = "none")]
    NoAction,
}

fn next_action(
    revision: u64,
    assignment: Option<&Assignment>,
    linked: Option<&AttemptView>,
    possible_receipt: bool,
) -> NextAction {
    use ActionKind::*;
    let action = |kind| NextAction { kind, owner: None };
    let Some(assignment) = assignment else {
        return action(if revision == 0 { Assign } else { NoAction });
    };
    let Some(link) = &assignment.link else {
        if possible_receipt {
            return action(Inspect);
        }
        return NextAction { kind: Dispatch, owner: Some(assignment.owner.clone()) };
    };
    let Some(run) = linked else { return action(Inspect) };
    if run.attempt != link.attempt {
        return action(Reconcile);
    }
    match run.observation.as_ref().map(|status| (status.state, status.cause)) {
        Some((State::Finished | State::Failed | State::Stopped, _)) => action(Assign),
        Some((State::Starting, _)) | Some((State::Unknown, Some(UnknownCause::Unconfirmed)))
            if !run.dispatch_confirmed =>
        {
            action(Confirm)
        }
        None if !run.dispatch_confirmed => action(Confirm),
        Some((state @ (State::Running | State::Blocked), _)) => {
            if let Some(note) = &run.step
                && note.step.kind == StepKind::Blocked
            {
                return NextAction { kind: Unblock, owner: note.step.needs.clone() };
            }
            action(if state == State::Blocked { Unblock } else { NoAction })
        }
        _ => action(Inspect),
    }
}

#[derive(Serialize)]
struct AssignmentView {
    #[serde(flatten)]
    assignment: Assignment,
    link_status: Option<&'static str>,
    ready_to_link_seconds: Option<u64>,
}

#[derive(Serialize)]
struct AttemptView {
    id: String,
    name: String,
    executor: Executor,
    attempt: NonZeroU32,
    dispatch_confirmed: bool,
    created_at: String,
    observation: Option<Status>,
    progress: Option<Progress>,
    step: Option<StepView>,
    previous_step: Option<StepView>,
}

#[derive(Serialize)]
struct Status {
    state: State,
    #[serde(skip_serializing_if = "Option::is_none")]
    cause: Option<UnknownCause>,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Freshness {
    Current,
    Unconfirmed,
    Historical,
}

#[derive(Serialize)]
struct StepView {
    #[serde(flatten)]
    step: Step,
    age_seconds: Option<u64>,
    blocked_seconds: Option<u64>,
    source: &'static str,
    freshness: Freshness,
}

impl StepView {
    fn new(step: Step, freshness: Freshness) -> Self {
        let age_seconds = elapsed(&step.updated_at, None);
        let blocked_seconds = step.block.as_ref().and_then(|block| {
            if block.ended_at.is_some() || matches!(freshness, Freshness::Current) {
                elapsed(&block.started_at, block.ended_at.as_deref())
            } else {
                None
            }
        });
        Self { step, age_seconds, blocked_seconds, source: "declared", freshness }
    }
}

fn elapsed(start: &str, end: Option<&str>) -> Option<u64> {
    let unix = |stamp| u64::try_from(OffsetDateTime::parse(stamp, &Rfc3339).ok()?.unix_timestamp()).ok();
    let end = match end {
        Some(stamp) => unix(stamp)?,
        None => SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).ok()?.as_secs(),
    };
    end.checked_sub(unix(start)?)
}

pub(super) fn dispatch_confirmed(run: &Run) -> bool {
    run.launch.native().is_some()
}

pub(super) fn show(store: &Store, repo: PathBuf, goal: String, record: Option<Coordinator>) -> Result<View> {
    let Coordinator { revision, assignment } = record.unwrap_or(Coordinator { revision: 0, assignment: None });
    const MAX_DETAIL: usize = 12;
    let mut sampled = Vec::new();
    let mut uninspected = Vec::new();
    let mut recent_terminal = Vec::new();
    let mut history = History::default();
    let mut incomplete = false;
    let mut probes = 0;
    let mut ids = store.runs()?;
    ids.reverse();
    let linked_id = assignment.as_ref().and_then(|assignment| assignment.link.as_ref()).map(|link| &link.run_id);
    let ready_since = assignment
        .as_ref()
        .filter(|assignment| assignment.link.is_none())
        .map(|assignment| assignment.assigned_at.as_str());
    // Resume retains the first launch's timestamp.
    let is_resumed = |run: &Run| ready_since.is_some() && run.launch_attempt() > NonZeroU32::MIN;
    let mut possible_receipt = false;
    if let Some(linked_id) = linked_id
        && let Some(index) = ids.iter().position(|id| id.as_ref().is_ok_and(|id| &id.to_string() == linked_id))
    {
        ids[..=index].rotate_right(1);
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    for id in ids {
        let Ok(id) = id else {
            incomplete = true;
            continue;
        };
        let preview = match store.load(&id) {
            Ok(run) if run.repo == repo && run.goal.as_deref() == Some(&goal) => run,
            Ok(_) => continue,
            Err(_) => {
                incomplete = true;
                // The unreadable manifest may hold this assignment's dispatch receipt.
                possible_receipt |= ready_since.is_some();
                continue;
            }
        };
        let linked = linked_id.is_some_and(|id| id == &preview.id);
        // A run may have finished before the coordinator could link its receipt.
        possible_receipt |= ready_since.is_some_and(|ready| preview.created_at.as_str() >= ready);
        // Failed launches have no native identity to resume. Other recorded states
        // can be superseded or disagree with the executor and need an observation.
        let durable_failure = matches!(preview.launch, Launch::Failed { .. });
        let can_probe =
            !durable_failure && sampled.len() < MAX_DETAIL && probes < MAX_DETAIL && Instant::now() < deadline;
        if !linked {
            if durable_failure && (recent_terminal.len() == MAX_DETAIL || sampled.len() == MAX_DETAIL) {
                history.terminal += 1;
                continue;
            }
            if !durable_failure && !can_probe && (sampled.len() == MAX_DETAIL || uninspected.len() == MAX_DETAIL) {
                history.uninspected += 1;
                possible_receipt |= is_resumed(&preview);
                continue;
            }
        }
        probes += usize::from(can_probe);
        let (lock, mut run) = if durable_failure {
            (None, preview)
        } else {
            match store.read_snapshot(&id, &repo, &goal) {
                Ok(Some(entry)) => entry,
                Ok(None) => continue,
                Err(_) => {
                    incomplete = true;
                    possible_receipt |= ready_since.is_some();
                    continue;
                }
            }
        };
        let (observation, progress) = if durable_failure {
            (Some(Status { state: State::Failed, cause: None }), None)
        } else if let Some(locked) = &lock
            && can_probe
        {
            let observation = runs::observe_snapshot(&mut run, &locked.dir, deadline);
            let last = progress::last(&run, &observation, &locked.dir, true);
            (Some(Status { state: observation.state(), cause: observation.cause() }), Some(last))
        } else {
            (None, None)
        };
        let state = observation.as_ref().map(|status| status.state);
        let terminal = matches!(state, Some(State::Finished | State::Failed | State::Stopped));
        let possibly_active = matches!(state, Some(State::Starting | State::Running | State::Blocked | State::Unknown));
        // An older attempt may still be doing the declared task, even when its PID is inaccessible.
        possible_receipt |= !terminal && (is_resumed(&run) || (ready_since.is_some() && possibly_active));
        let saved = match &lock {
            Some(locked) => match record::read::<Step>(&locked.dir.join(STEP_FILE)) {
                Ok(saved) => saved,
                Err(_) => {
                    incomplete = true;
                    None
                }
            },
            _ => None,
        };
        let (step, previous_step) = match saved {
            Some(note) if note.attempt < run.launch_attempt() => {
                (None, Some(StepView::new(note, Freshness::Historical)))
            }
            Some(note) if note.attempt == run.launch_attempt() => match observation.as_ref().map(|status| status.state)
            {
                Some(State::Finished | State::Failed | State::Stopped) => {
                    (None, Some(StepView::new(note, Freshness::Historical)))
                }
                Some(State::Running | State::Blocked) => (Some(StepView::new(note, Freshness::Current)), None),
                _ => (Some(StepView::new(note, Freshness::Unconfirmed)), None),
            },
            _ => (None, None),
        };
        let attempt = AttemptView {
            attempt: run.launch_attempt(),
            dispatch_confirmed: dispatch_confirmed(&run),
            executor: run.launch.target().executor(),
            id: run.id,
            name: run.name,
            created_at: run.created_at,
            observation,
            progress,
            step,
            previous_step,
        };
        if linked || (!durable_failure && attempt.observation.is_some()) {
            sampled.push(attempt);
        } else if durable_failure {
            recent_terminal.push(attempt);
        } else {
            uninspected.push(attempt);
        }
    }
    let uninspected_slots = MAX_DETAIL - sampled.len();
    history.uninspected += uninspected.len().saturating_sub(uninspected_slots);
    sampled.extend(uninspected.into_iter().take(uninspected_slots));
    let terminal_slots = MAX_DETAIL - sampled.len();
    history.terminal += recent_terminal.len().saturating_sub(terminal_slots);
    sampled.extend(recent_terminal.into_iter().take(terminal_slots));
    let linked = assignment
        .as_ref()
        .and_then(|assignment| assignment.link.as_ref())
        .and_then(|link| sampled.iter().find(|run| run.id == link.run_id));
    let next_action = next_action(revision, assignment.as_ref(), linked, possible_receipt);
    let assignment = assignment.map(|assignment| {
        let link_status = assignment.link.as_ref().map(|link| match linked {
            Some(run) if run.attempt == link.attempt => "current",
            Some(_) => "superseded",
            None => "unavailable",
        });
        let ready_to_link_seconds =
            assignment.link.as_ref().and_then(|link| elapsed(&assignment.assigned_at, Some(&link.linked_at)));
        AssignmentView { assignment, link_status, ready_to_link_seconds }
    });
    Ok(View { goal, repo, revision, assignment, runs: sampled, history, incomplete, next_action })
}
