use super::{ActionKind, Assignment, Freshness, Step};
use crate::work::Response;
use std::fmt;

impl ActionKind {
    fn label(&self) -> &'static str {
        match self {
            Self::Assign => "Declare the next assignment",
            Self::Dispatch => "Link the existing dispatch receipt or dispatch the declared task",
            Self::Confirm => "Confirm the linked dispatch",
            Self::Inspect => "Inspect the linked attempt",
            Self::Reconcile => "Reconcile the link with the latest attempt",
            Self::Unblock => "Resolve the blocker",
            Self::NoAction => "No outstanding action",
        }
    }
}

impl fmt::Display for Response {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Show(view) => {
                writeln!(
                    out,
                    "Goal {} ({}) • revision {}",
                    view.goal.escape_debug(),
                    view.repo.as_os_str().to_string_lossy().escape_debug(),
                    view.revision
                )?;
                match &view.assignment {
                    Some(declared) => {
                        print_assignment(out, &declared.assignment, declared.link_status)?;
                        if let Some(seconds) = declared.ready_to_link_seconds {
                            writeln!(out, "Time from assignment to link {seconds}s")?;
                        }
                    }
                    None => writeln!(out, "Next: unassigned")?,
                }
                let label = if matches!(view.next_action.kind, ActionKind::Inspect)
                    && view.assignment.as_ref().is_some_and(|declared| declared.assignment.link.is_none())
                {
                    "Inspect existing attempts before dispatching"
                } else {
                    view.next_action.kind.label()
                };
                write!(out, "Next action • {label}")?;
                if let Some(owner) = &view.next_action.owner {
                    write!(out, " • {}", owner.escape_debug())?;
                }
                writeln!(out)?;
                for run in &view.runs {
                    let state = run
                        .observation
                        .as_ref()
                        .map_or("status not refreshed", |observation| observation.state.as_str());
                    let confirmation = if run.dispatch_confirmed { "" } else { " • dispatch unconfirmed" };
                    writeln!(
                        out,
                        "{} attempt {} • {} • {}{confirmation}",
                        run.id,
                        run.attempt,
                        run.name.escape_debug(),
                        state
                    )?;
                    if let Some(progress) = &run.progress {
                        if let Some(updated) = &progress.updated {
                            writeln!(out, "  Last evidence: {} ({}s ago)", progress.kind, updated.age_seconds)?;
                        } else {
                            writeln!(out, "  Last evidence: {}", progress.kind)?;
                        }
                    }
                    if let Some(note) = run.step.as_ref().or(run.previous_step.as_ref()) {
                        let label = match note.freshness {
                            Freshness::Current => "  Declared",
                            Freshness::Unconfirmed => "  Unconfirmed",
                            Freshness::Historical => "  Previous",
                        };
                        print_step(out, label, &note.step)?;
                        if let Some(seconds) = note.blocked_seconds {
                            writeln!(out, "  Declared blocked duration {seconds}s")?;
                        }
                    }
                }
                if view.history.terminal > 0 || view.history.uninspected > 0 {
                    writeln!(
                        out,
                        "Omitted {} terminal and {} uninspected runs.",
                        view.history.terminal, view.history.uninspected
                    )?;
                    if view.history.uninspected > 0 {
                        writeln!(out, "Uninspected runs may still be active.")?;
                    }
                    writeln!(out, "Full history • herder ls --goal GOAL --repo PATH")?;
                }
                if view.incomplete {
                    writeln!(out, "Some run records or step notes could not be read")?;
                }
                Ok(())
            }
            Self::Assignment(record) => {
                writeln!(out, "Assignment revision {}", record.revision)?;
                match &record.assignment {
                    Some(assignment) => print_assignment(out, assignment, None),
                    None => writeln!(out, "Next: unassigned"),
                }
            }
            Self::Step(step) => print_step(out, "Declared", step),
        }
    }
}

fn print_assignment(out: &mut fmt::Formatter<'_>, assignment: &Assignment, status: Option<&str>) -> fmt::Result {
    writeln!(out, "Next: {} • owner {}", assignment.task.escape_debug(), assignment.owner.escape_debug())?;
    if let Some(link) = &assignment.link {
        write!(out, "Linked: {} attempt {} at {}", link.run_id, link.attempt, link.linked_at)?;
        if let Some(status) = status {
            write!(out, " • {status}")?;
        }
        writeln!(out)?;
    }
    Ok(())
}

fn print_step(out: &mut fmt::Formatter<'_>, indent: &str, step: &Step) -> fmt::Result {
    write!(
        out,
        "{indent} {} • {} • {} at {}",
        step.kind.label(),
        step.text.escape_debug(),
        step.actor.escape_debug(),
        step.updated_at
    )?;
    if let Some(needs) = &step.needs {
        write!(out, " • needs {}", needs.escape_debug())?;
    }
    writeln!(out)
}
