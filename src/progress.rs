use crate::{
    domain::{Executor, Observation, Run, State, UnknownCause},
    store,
};
use serde::Serialize;
use std::{num::NonZeroU32, path::Path, time::SystemTime};

#[derive(Serialize)]
pub struct Progress {
    pub attempt: NonZeroU32,
    pub kind: &'static str,
    #[serde(flatten)]
    pub updated: Option<Updated>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cause: Option<UnknownCause>,
}

#[derive(Serialize)]
pub struct Updated {
    pub updated_at: String,
    pub age_seconds: u64,
}

pub fn last(run: &Run, observation: &Observation, dir: &Path, refreshed: bool) -> Progress {
    let attempt = run.launch_attempt();
    let executor = run.launch.target().executor();
    let (kind, modified) = if executor == Executor::Claude {
        match store::nonempty_report_metadata(&dir.join(run.launch_report_name())) {
            Some(report) => ("report_updated", report.modified().ok()),
            _ if refreshed && observation.state() == State::Running && run.launch.native().is_some() => {
                ("executor_reports_working", None)
            }
            _ => ("no_progress_observed", None),
        }
    } else {
        stream(&dir.join(run.launch_events_name()), executor).unwrap_or(("no_progress_observed", None))
    };
    let updated = modified.filter(|time| *time >= SystemTime::UNIX_EPOCH).and_then(|time| {
        let age = SystemTime::now().duration_since(time).ok()?;
        Some(Updated { updated_at: store::timestamp_at(time), age_seconds: age.as_secs() })
    });
    Progress { attempt, kind, updated, cause: observation.cause() }
}

pub fn codex_turn_completed(path: &Path) -> bool {
    event_tail(path).is_some_and(|events| {
        events
            .json_records()
            .filter_map(|event| match event["type"].as_str() {
                Some("turn.completed") => Some(true),
                Some("turn.started" | "turn.failed") => Some(false),
                _ => None,
            })
            .last()
            == Some(true)
    })
}

/// The newest window of an attempt's event stream, read as whole records.
const EVENT_TAIL_BYTES: u64 = 256 * 1024;

fn event_tail(path: &Path) -> Option<crate::tail::BoundedTail> {
    crate::tail::BoundedTail::read(path, EVENT_TAIL_BYTES).ok().flatten()
}

fn stream(path: &Path, executor: Executor) -> Option<(&'static str, Option<SystemTime>)> {
    let events = event_tail(path)?;
    let kind = events
        .json_records()
        .filter_map(|event| match (executor, event["type"].as_str(), event["item"]["type"].as_str()) {
            (Executor::Codex, Some("thread.started"), _) => Some("session_opened"),
            (Executor::Codex, Some("turn.started"), _) => Some("turn_started"),
            (Executor::Codex, Some("turn.completed"), _) => Some("turn_completed"),
            (Executor::Codex, Some("turn.failed"), _) => Some("turn_failed"),
            (Executor::Codex, Some("item.started"), Some("command_execution")) => Some("command_started"),
            (Executor::Codex, Some("item.completed"), Some("command_execution")) => Some("command_completed"),
            (Executor::Codex, Some("item.started" | "item.updated" | "item.completed"), _) => Some("item_updated"),
            (Executor::Vibe, Some("message"), _) => Some("message"),
            (Executor::Vibe, Some("callback"), _) => Some("callback"),
            // Unified stream: reasoning and effects describe real work; hook checkpoints and their
            // notices are plumbing and must not mask the latest meaningful kind.
            (Executor::Vibe, Some("reasoning"), _) => Some("thinking"),
            (Executor::Vibe, Some("effect"), _) => {
                Some(crate::tail::tool_name(event["detail"]["kind"].as_str().unwrap_or("tool")))
            }
            (Executor::Vibe, Some("checkpoint"), _) if event["kind"].as_str() == Some("hook_run") => None,
            (Executor::Vibe, Some("notice"), _) => None,
            (Executor::Vibe, None | Some("session_start" | "session_started"), _)
                if event["sessionId"].as_str().is_some() =>
            {
                Some("session_opened")
            }
            (Executor::Agy, _, _) => Some(match event["event"].as_str() {
                Some("init") => "session_opened",
                Some("step_update") => "item_updated",
                _ => "event_stream_updated",
            }),
            _ => Some("event_stream_updated"),
        })
        .last()
        .unwrap_or("event_stream_updated");
    Some((kind, events.modified))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn serializes_timestamp_and_age_together_or_not_at_all() {
        let attempt = NonZeroU32::new(2).unwrap();
        let with = Progress {
            attempt,
            kind: "turn_started",
            updated: Some(Updated { updated_at: "2026-01-02T03:04:05Z".into(), age_seconds: 7 }),
            cause: Some(UnknownCause::Unconfirmed),
        };
        let without = Progress { attempt, kind: "no_progress_observed", updated: None, cause: None };
        assert_eq!(
            serde_json::to_string(&with).unwrap(),
            r#"{"attempt":2,"kind":"turn_started","updated_at":"2026-01-02T03:04:05Z","age_seconds":7,"cause":"unconfirmed"}"#
        );
        assert_eq!(serde_json::to_string(&without).unwrap(), r#"{"attempt":2,"kind":"no_progress_observed"}"#);
        assert_eq!(
            serde_json::to_value(&without).unwrap(),
            serde_json::json!({"attempt":2,"kind":"no_progress_observed"})
        );
        assert_eq!(
            serde_json::to_string_pretty(&with).unwrap(),
            "{\n  \"attempt\": 2,\n  \"kind\": \"turn_started\",\n  \"updated_at\": \"2026-01-02T03:04:05Z\",\n  \"age_seconds\": 7,\n  \"cause\": \"unconfirmed\"\n}"
        );
    }

    #[test]
    fn window_starting_right_after_a_newline_keeps_its_first_record() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("events.jsonl");
        let first = r#"{"type":"turn.started"}"#;
        // One 256 KiB window starting on `first`, preceded by an 11-byte prefix whose last byte is
        // a newline. Reverting the preceding-byte check drops `first` as a partial line.
        let head = format!("{}\n", "x".repeat(10));
        let window = EVENT_TAIL_BYTES as usize;
        let pad_body = window - first.len() - 2 * "\n".len() - r#"{"type":"pad","p":""}"#.len();
        let pad = format!(r#"{{"type":"pad","p":"{}"}}"#, "y".repeat(pad_body));
        let suffix = format!("{first}\n{pad}\n");
        assert_eq!(suffix.len(), window, "the window must be exactly one 256 KiB read");
        std::fs::write(&path, format!("{head}{suffix}")).unwrap();
        let tail = event_tail(&path).expect("window reads");
        assert_eq!(tail.window_start, head.len() as u64, "the window starts right after the newline");
        let types: Vec<String> =
            tail.json_records().filter_map(|event| event["type"].as_str().map(str::to_owned)).collect();
        assert_eq!(types, vec!["turn.started", "pad"], "a record at the window start must survive");
        // Without the newline before it the same window opens mid-record, so that line drops.
        let mut bytes = std::fs::read(&path).unwrap();
        bytes[head.len() - 1] = b'x';
        std::fs::write(&path, bytes).unwrap();
        let types: Vec<String> = event_tail(&path)
            .unwrap()
            .json_records()
            .filter_map(|event| event["type"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(types, vec!["pad"], "a window opening mid-record drops only its partial first line");
    }
}
