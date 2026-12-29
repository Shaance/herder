//! Structured `--tail N` event decoding from the bounded tail of an attempt's `events*.jsonl`.
//! Raw `lines` stay byte-compatible; `events` carry normalized, display-safe summaries parsed
//! from full JSON lines before any line truncation.

use crate::{
    domain::Executor,
    text::{bounded_detail, single_line},
};
use serde::Serialize;
use serde_json::Value;
use std::{
    fs::File,
    io::{Read, Seek, SeekFrom},
    path::Path,
};

/// Bounded read: events streams grow to multi-MB; the structured tail only needs the newest window.
const EVENT_TAIL_BYTES: u64 = 2 * 1024 * 1024;
const SUMMARY_LIMIT: usize = 240;
const DETAIL_LIMIT: usize = 2048;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TailEventKind {
    Tool,
    Think,
    Message,
    Todo,
    Error,
    Hook,
    Lifecycle,
}

#[derive(Clone, Debug, Serialize)]
pub struct TailEvent {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ts: Option<String>,
    pub kind: TailEventKind,
    pub name: String,
    pub summary: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
}

/// One structured event read from the tail window, before hook filtering.
struct TailLine {
    event: TailEvent,
    hook: bool,
}

pub struct TailView {
    pub path: String,
    pub lines: Vec<String>,
    pub events: Vec<TailEvent>,
    pub hooks_hidden: usize,
}

/// Read the bounded tail of `path` once: the newest `count` raw lines (400-byte capped, as before)
/// plus structured `events` parsed from complete JSON lines. Hook checkpoints and notices are
/// counted in `hooks_hidden` rather than crowding out the last `count` meaningful events.
pub fn read(path: &Path, count: usize, executor: Executor) -> Result<TailView, String> {
    let content = read_raw_window(path)?;
    let text = String::from_utf8_lossy(&content);
    let raw: Vec<_> = text.lines().collect();
    if raw.is_empty() {
        return Ok(TailView { path: path.display().to_string(), lines: vec![], events: vec![], hooks_hidden: 0 });
    }
    let lines = raw
        .iter()
        .rev()
        .take(count)
        .map(|line| match line.char_indices().nth(500) {
            Some((cut, _)) => format!("{} ...[+{} bytes]", &line[..cut], line.len() - cut),
            None => (*line).to_owned(),
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let mut meaningful = Vec::new();
    let mut hooks_hidden = 0usize;
    for line in raw.iter() {
        let Ok(value) = serde_json::from_str::<Value>(line) else { continue };
        let Some(parsed) = parse_event(&value, executor) else { continue };
        if parsed.hook {
            hooks_hidden += 1;
        } else {
            meaningful.push(parsed.event);
        }
    }
    let events = meaningful.split_off(meaningful.len().saturating_sub(count));
    Ok(TailView { path: path.display().to_string(), lines, events, hooks_hidden })
}

/// Raw bytes from at most the newest `EVENT_TAIL_BYTES`, aligned to a line start unless the whole
/// file fits.
fn read_raw_window(path: &Path) -> Result<Vec<u8>, String> {
    let mut file = File::open(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("tail: stream does not exist yet: {}", path.display())
        } else {
            format!("tail: cannot read {}: {error}", path.display())
        }
    })?;
    let len = file.metadata().map_err(|error| format!("tail: cannot read {}: {error}", path.display()))?.len();
    let start = len.saturating_sub(EVENT_TAIL_BYTES);
    if start > 0 {
        file.seek(SeekFrom::Start(start)).map_err(|error| format!("tail: cannot read {}: {error}", path.display()))?;
    }
    let mut bytes = Vec::new();
    file.take(EVENT_TAIL_BYTES)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("tail: cannot read {}: {error}", path.display()))?;
    if start > 0
        && let Some(newline) = bytes.iter().position(|&b| b == b'\n')
    {
        bytes.drain(..=newline);
    }
    Ok(bytes)
}

fn parse_event(value: &Value, executor: Executor) -> Option<TailLine> {
    match executor {
        Executor::Codex => parse_codex(value).or_else(|| parse_generic(value)),
        Executor::Vibe => parse_vibe(value).or_else(|| parse_generic(value)),
        Executor::Agy => parse_agy(value).or_else(|| parse_generic(value)),
        Executor::Claude => parse_generic(value),
    }
}

fn parse_vibe(value: &Value) -> Option<TailLine> {
    let kind = value.get("type").and_then(Value::as_str)?;
    let ts = timestamp(value);
    let duration_ms = updated_duration(value);
    match kind {
        "effect" => {
            let detail = value.get("detail")?;
            let tool_kind = detail.get("kind").and_then(Value::as_str).unwrap_or("tool");
            let name = tool_name(tool_kind).to_owned();
            let display = detail.get("display");
            let summary = display
                .and_then(|display| display.get("settledMessage").and_then(Value::as_str))
                .filter(|text| !text.is_empty())
                .map(|text| text.to_owned())
                .or_else(|| {
                    display
                        .and_then(|display| display.get("summary").and_then(Value::as_str))
                        .filter(|text| !text.is_empty())
                        .map(|text| text.to_owned())
                })
                .unwrap_or_else(|| name.clone());
            let state = value.get("state");
            let status = state.and_then(|state| state.get("status")).and_then(Value::as_str).map(normalize_status);
            let output =
                state.and_then(|state| state.get("outputText").and_then(Value::as_str)).filter(|text| !text.is_empty());
            let input = detail.get("input");
            let tool_detail = if tool_kind == "todo" {
                input
                    .and_then(|input| input.get("todos"))
                    .and_then(Value::as_array)
                    .map(|todos| {
                        todos
                            .iter()
                            .filter_map(|todo| {
                                let content = todo.get("content").and_then(Value::as_str)?;
                                let mark = match todo.get("status").and_then(Value::as_str) {
                                    Some("completed") => "[x]",
                                    Some("in_progress") => "[~]",
                                    _ => "[ ]",
                                };
                                Some(format!("{mark} {content}"))
                            })
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .filter(|text| !text.is_empty())
            } else {
                let command = input.and_then(|input| input.get("command")).and_then(Value::as_str);
                let args = input
                    .filter(|input| input.get("command").is_none())
                    .filter(|input| input.is_object() && !input.as_object().is_some_and(|map| map.is_empty()))
                    .map(Value::to_string);
                let head = command.map(str::to_owned).or(args).unwrap_or_default();
                match (head.is_empty(), output) {
                    (false, Some(output)) => Some(format!("{head}\n{output}")),
                    (false, None) => Some(head),
                    (true, Some(output)) => Some(output.to_owned()),
                    (true, None) => None,
                }
            }
            .map(|text| bounded_detail(&text, DETAIL_LIMIT));
            let event = TailEvent {
                ts,
                kind: if tool_kind == "todo" { TailEventKind::Todo } else { TailEventKind::Tool },
                name,
                summary: single_line(&summary, SUMMARY_LIMIT),
                detail: tool_detail,
                status,
                duration_ms,
            };
            Some(TailLine { event, hook: false })
        }
        "reasoning" => {
            let summary = value
                .get("summary")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(|text| text.to_owned())
                .or_else(|| {
                    value
                        .get("text")
                        .and_then(Value::as_str)
                        .and_then(|text| text.lines().map(str::trim).find(|line| !line.is_empty()))
                        .map(|text| text.to_owned())
                })
                .unwrap_or_else(|| "thinking".into());
            let detail = value.get("text").and_then(Value::as_str).map(|text| bounded_detail(text, DETAIL_LIMIT));
            let event = TailEvent {
                ts,
                kind: TailEventKind::Think,
                name: "thinking".into(),
                summary: single_line(&summary, SUMMARY_LIMIT),
                detail,
                status: None,
                duration_ms,
            };
            Some(TailLine { event, hook: false })
        }
        "message" => {
            let role = value.get("role").and_then(Value::as_str).unwrap_or("message");
            let text = message_text(value.get("content"));
            let first = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or(role);
            let event = TailEvent {
                ts,
                kind: TailEventKind::Message,
                name: role.to_owned(),
                summary: single_line(first, SUMMARY_LIMIT),
                detail: (!text.is_empty()).then(|| bounded_detail(&text, DETAIL_LIMIT)),
                status: None,
                duration_ms,
            };
            Some(TailLine { event, hook: false })
        }
        "checkpoint" | "notice" => {
            let message = value
                .get("message")
                .and_then(Value::as_str)
                .map(|text| single_line(text, SUMMARY_LIMIT))
                .unwrap_or_else(|| kind.to_owned());
            let name = value
                .get("kind")
                .and_then(Value::as_str)
                .or_else(|| value.pointer("/detail/kind").and_then(Value::as_str))
                .unwrap_or(kind)
                .to_owned();
            let hook = kind == "notice" || name == "hook_run";
            let event = TailEvent {
                ts,
                kind: if hook { TailEventKind::Hook } else { TailEventKind::Lifecycle },
                name,
                summary: message,
                detail: None,
                status: None,
                duration_ms,
            };
            Some(TailLine { event, hook })
        }
        _ => None,
    }
}

fn parse_codex(value: &Value) -> Option<TailLine> {
    let kind = value.get("type").and_then(Value::as_str)?;
    let ts = timestamp(value);
    match kind {
        "thread.started" => Some(TailLine {
            event: TailEvent {
                ts,
                kind: TailEventKind::Lifecycle,
                name: "thread_started".into(),
                summary: "thread started".into(),
                detail: None,
                status: None,
                duration_ms: None,
            },
            hook: false,
        }),
        "turn.started" | "turn.completed" | "turn.failed" => {
            let name = kind.replace('.', "_");
            let summary = match kind {
                "turn.completed" => "turn completed".into(),
                "turn.failed" => single_line(
                    value.pointer("/error/message").and_then(Value::as_str).unwrap_or("turn failed"),
                    SUMMARY_LIMIT,
                ),
                _ => "turn started".into(),
            };
            let status = (kind == "turn.failed").then(|| "error".into());
            Some(TailLine {
                event: TailEvent {
                    ts,
                    kind: TailEventKind::Lifecycle,
                    name,
                    summary,
                    detail: None,
                    status,
                    duration_ms: None,
                },
                hook: false,
            })
        }
        "error" => {
            let summary = single_line(value.get("message").and_then(Value::as_str).unwrap_or("error"), SUMMARY_LIMIT);
            Some(TailLine {
                event: TailEvent {
                    ts,
                    kind: TailEventKind::Error,
                    name: "error".into(),
                    summary,
                    detail: None,
                    status: Some("error".into()),
                    duration_ms: None,
                },
                hook: false,
            })
        }
        "item.started" | "item.updated" | "item.completed" => {
            let item = value.get("item")?;
            let item_kind = item.get("type").and_then(Value::as_str).unwrap_or("item");
            let status = Some(if kind == "item.completed" { "ok".into() } else { "running".into() });
            let event = match item_kind {
                "command_execution" => {
                    let command = item.get("command").and_then(Value::as_str).unwrap_or("");
                    let summary = if command.is_empty() {
                        "command_execution".into()
                    } else {
                        single_line(command, SUMMARY_LIMIT)
                    };
                    let output = item
                        .get("aggregated_output")
                        .and_then(Value::as_str)
                        .filter(|text| !text.is_empty())
                        .map(|text| bounded_detail(text, DETAIL_LIMIT));
                    let detail = match (&output, command.is_empty()) {
                        (Some(output), false) => Some(bounded_detail(&format!("{command}\n{output}"), DETAIL_LIMIT)),
                        (Some(output), true) => Some(output.clone()),
                        (None, false) => Some(bounded_detail(command, DETAIL_LIMIT)),
                        (None, true) => None,
                    };
                    let exit_failed = item.get("exit_code").and_then(Value::as_i64).is_some_and(|code| code != 0);
                    let event_status = (exit_failed).then(|| "error".to_owned()).or(status);
                    TailEvent {
                        ts,
                        kind: TailEventKind::Tool,
                        name: "command".into(),
                        summary,
                        detail,
                        status: event_status,
                        duration_ms: None,
                    }
                }
                "mcp_tool_call" => {
                    let server = item.get("server").and_then(Value::as_str).unwrap_or("");
                    let tool = item.get("tool").and_then(Value::as_str).unwrap_or("tool");
                    let label = if server.is_empty() { tool.to_owned() } else { format!("{server}.{tool}") };
                    let args = item.get("arguments").filter(|value| !value.is_null()).map(Value::to_string);
                    let detail = args.map(|args| bounded_detail(&args, DETAIL_LIMIT));
                    let failed = item.get("error").is_some_and(|error| !error.is_null());
                    TailEvent {
                        ts,
                        kind: TailEventKind::Tool,
                        name: label.clone(),
                        summary: single_line(&label, SUMMARY_LIMIT),
                        detail,
                        status: failed.then(|| "error".to_owned()).or(status),
                        duration_ms: None,
                    }
                }
                "tool_call" => {
                    let tool = item.get("tool").and_then(Value::as_str).unwrap_or("tool");
                    TailEvent {
                        ts,
                        kind: TailEventKind::Tool,
                        name: tool.to_owned(),
                        summary: single_line(tool, SUMMARY_LIMIT),
                        detail: None,
                        status,
                        duration_ms: None,
                    }
                }
                "reasoning" => {
                    let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                    let summary = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("thinking");
                    TailEvent {
                        ts,
                        kind: TailEventKind::Think,
                        name: "thinking".into(),
                        summary: single_line(summary, SUMMARY_LIMIT),
                        detail: (!text.is_empty()).then(|| bounded_detail(text, DETAIL_LIMIT)),
                        status: None,
                        duration_ms: None,
                    }
                }
                "agent_message" => {
                    let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                    let summary = text.lines().map(str::trim).find(|line| !line.is_empty()).unwrap_or("assistant");
                    TailEvent {
                        ts,
                        kind: TailEventKind::Message,
                        name: "assistant".into(),
                        summary: single_line(summary, SUMMARY_LIMIT),
                        detail: (!text.is_empty()).then(|| bounded_detail(text, DETAIL_LIMIT)),
                        status: None,
                        duration_ms: None,
                    }
                }
                "error" => {
                    let message = item.get("message").and_then(Value::as_str).unwrap_or("error");
                    TailEvent {
                        ts,
                        kind: TailEventKind::Error,
                        name: "error".into(),
                        summary: single_line(message, SUMMARY_LIMIT),
                        detail: None,
                        status: Some("error".into()),
                        duration_ms: None,
                    }
                }
                other => TailEvent {
                    ts,
                    kind: TailEventKind::Tool,
                    name: other.to_owned(),
                    summary: single_line(other, SUMMARY_LIMIT),
                    detail: None,
                    status,
                    duration_ms: None,
                },
            };
            Some(TailLine { event, hook: false })
        }
        _ => None,
    }
}

fn parse_agy(value: &Value) -> Option<TailLine> {
    let event = value.get("event").and_then(Value::as_str)?;
    let ts = value.get("timestamp").and_then(Value::as_str).map(|text| text.to_owned());
    match event {
        "init" => Some(TailLine {
            event: TailEvent {
                ts,
                kind: TailEventKind::Lifecycle,
                name: "init".into(),
                summary: "session initialized".into(),
                detail: value.get("conversation_id").and_then(Value::as_str).map(str::to_owned),
                status: None,
                duration_ms: None,
            },
            hook: false,
        }),
        "step_update" => {
            let name = value
                .get("step_type")
                .or_else(|| value.get("step"))
                .and_then(Value::as_str)
                .unwrap_or("step_update")
                .to_owned();
            let summary = value
                .get("title")
                .or_else(|| value.get("message"))
                .or_else(|| value.get("content"))
                .and_then(Value::as_str)
                .map(|text| single_line(text, SUMMARY_LIMIT))
                .unwrap_or_else(|| single_line(&name, SUMMARY_LIMIT));
            Some(TailLine {
                event: TailEvent {
                    ts,
                    kind: TailEventKind::Tool,
                    name,
                    summary,
                    detail: None,
                    status: None,
                    duration_ms: None,
                },
                hook: false,
            })
        }
        "result" => Some(TailLine {
            event: TailEvent {
                ts,
                kind: TailEventKind::Lifecycle,
                name: "result".into(),
                summary: single_line(value.get("status").and_then(Value::as_str).unwrap_or("result"), SUMMARY_LIMIT),
                detail: None,
                status: None,
                duration_ms: None,
            },
            hook: false,
        }),
        _ => None,
    }
}

/// Fallback for unrecognized shapes: keep a lifecycle row instead of failing the tail.
fn parse_generic(value: &Value) -> Option<TailLine> {
    let name = value
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| value.get("event").and_then(Value::as_str))
        .or_else(|| value.get("kind").and_then(Value::as_str))?;
    let summary = value
        .get("message")
        .or_else(|| value.get("title"))
        .and_then(Value::as_str)
        .map(|text| single_line(text, SUMMARY_LIMIT))
        .unwrap_or_else(|| single_line(name, SUMMARY_LIMIT));
    let ts = timestamp(value);
    Some(TailLine {
        event: TailEvent {
            ts,
            kind: TailEventKind::Lifecycle,
            name: name.to_owned(),
            summary,
            detail: None,
            status: None,
            duration_ms: updated_duration(value),
        },
        hook: false,
    })
}

/// Normalized short tool label for a Vibe unified `detail.kind`, shared with `progress.rs`.
pub fn tool_name(kind: &str) -> &'static str {
    match kind {
        "shell" => "bash",
        "file_read" => "read_file",
        "file_edit" => "edit",
        "file_write" => "write_file",
        "file_search" => "file_search",
        "web_search" => "web_search",
        "web_fetch" => "web_fetch",
        "todo" => "todo",
        "skill" => "skill",
        "scratchpad" => "scratchpad",
        _ => "tool",
    }
}

fn normalize_status(status: &str) -> String {
    match status {
        "completed" | "success" => "ok".into(),
        "failed" | "error" | "cancelled" => "error".into(),
        "running" | "in_progress" | "pending" => "running".into(),
        "skipped" => "ok".into(),
        other => other.to_owned(),
    }
}

fn message_text(content: Option<&Value>) -> String {
    let Some(content) = content else { return String::new() };
    match content {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter_map(|part| match part {
                Value::String(text) => Some(text.clone()),
                _ => {
                    part.get("text").or_else(|| part.get("content")).and_then(Value::as_str).map(|text| text.to_owned())
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// RFC 3339 UTC string from a millisecond `createdAt`, or an existing `timestamp`/`ts` string.
fn timestamp(value: &Value) -> Option<String> {
    for key in ["createdAt", "timestamp", "ts"] {
        match value.get(key) {
            Some(Value::Number(number)) => {
                if let Some(millis) = number.as_i64()
                    && millis > 0
                {
                    return Some(format_millis(millis));
                }
            }
            Some(Value::String(text)) if !text.is_empty() => return Some(text.clone()),
            _ => {}
        }
    }
    None
}

fn format_millis(millis: i64) -> String {
    let secs = millis / 1000;
    let date = time::OffsetDateTime::from_unix_timestamp(secs).unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
        date.year(),
        u8::from(date.month()),
        date.day(),
        date.hour(),
        date.minute(),
        date.second()
    )
}

fn updated_duration(value: &Value) -> Option<u64> {
    let created = value.get("createdAt").and_then(Value::as_i64)?;
    let updated = value.get("updatedAt").and_then(Value::as_i64)?;
    u64::try_from(updated.checked_sub(created)?.max(0)).ok()
}

/// Test-only constructors and parsers exercised directly by unit tests.
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(value: Value, executor: Executor) -> Option<TailLine> {
        parse_event(&value, executor)
    }

    #[test]
    fn vibe_effect_maps_kinds_sums_and_status() {
        let event = json!({
            "type": "effect", "createdAt": 1798563826846_i64, "updatedAt": 1798563827318_i64,
            "detail": {
                "toolName": "file_system.read_file", "kind": "file_read",
                "display": {"summary": "Reading src/main.rs", "settledMessage": "src/main.rs"},
            },
            "state": {"status": "completed", "outputText": "fn main() {}"},
        });
        let parsed = parse(event, Executor::Vibe).unwrap();
        assert!(!parsed.hook);
        assert_eq!(parsed.event.kind, TailEventKind::Tool);
        assert_eq!(parsed.event.name, "read_file");
        assert_eq!(parsed.event.summary, "src/main.rs");
        assert_eq!(parsed.event.status.as_deref(), Some("ok"));
        assert_eq!(parsed.event.duration_ms, Some(472));
        assert_eq!(parsed.event.detail.as_deref(), Some("fn main() {}"));
        assert!(parsed.event.ts.as_deref().unwrap().ends_with('Z'));
        for (kind, label) in [
            ("shell", "bash"),
            ("file_edit", "edit"),
            ("file_write", "write_file"),
            ("web_search", "web_search"),
            ("todo", "todo"),
            ("surprise", "tool"),
        ] {
            assert_eq!(tool_name(kind), label);
        }
    }

    #[test]
    fn vibe_hooks_and_notices_are_flagged_for_hiding() {
        let checkpoint = json!({
            "type": "checkpoint", "kind": "hook_run", "message": "Hook builtin:session_start_context continued",
        });
        let notice = json!({
            "type": "notice", "level": "info", "message": "Running hooks", "detail": {"kind": "hook_run_started"},
        });
        for raw in [checkpoint, notice] {
            let parsed = parse(raw, Executor::Vibe).unwrap();
            assert!(parsed.hook);
            assert_eq!(parsed.event.kind, TailEventKind::Hook);
        }
    }

    #[test]
    fn vibe_reasoning_and_todo_detail_are_bounded_and_single_line() {
        let reasoning = json!({
            "type": "reasoning", "text": "first line\nsecond line", "summary": [],
        });
        let parsed = parse(reasoning, Executor::Vibe).unwrap();
        assert_eq!(parsed.event.kind, TailEventKind::Think);
        assert_eq!(parsed.event.name, "thinking");
        assert_eq!(parsed.event.summary, "first line");
        assert_eq!(parsed.event.detail.as_deref(), Some("first line\nsecond line"));
        let message = json!({
            "type": "message", "role": "assistant", "content": [{"type": "text", "text": "Header\n\nBody"}],
        });
        let parsed = parse(message, Executor::Vibe).unwrap();
        assert_eq!(parsed.event.kind, TailEventKind::Message);
        assert_eq!(parsed.event.name, "assistant");
        assert_eq!(parsed.event.summary, "Header");
    }

    #[test]
    fn codex_item_completed_command_parses_command_output_and_exit() {
        let event = json!({
            "type": "item.completed",
            "item": {
                "id": "item_1", "type": "command_execution", "command": "cargo test",
                "aggregated_output": "ok", "exit_code": 1, "status": "completed",
            },
        });
        let parsed = parse(event, Executor::Codex).unwrap();
        assert_eq!(parsed.event.kind, TailEventKind::Tool);
        assert_eq!(parsed.event.name, "command");
        assert_eq!(parsed.event.summary, "cargo test");
        assert_eq!(parsed.event.status.as_deref(), Some("error"));
        assert!(parsed.event.detail.as_deref().unwrap().contains("cargo test"));
        assert!(parsed.event.detail.as_deref().unwrap().contains("ok"));
        let started = json!({
            "type": "item.started",
            "item": {"id": "item_2", "type": "command_execution", "command": "sleep 1", "status": "in_progress"},
        });
        let parsed = parse(started, Executor::Codex).unwrap();
        assert_eq!(parsed.event.status.as_deref(), Some("running"));
    }

    #[test]
    fn long_lines_parse_before_any_truncation_and_hook_spam_is_hidden() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("events.jsonl");
        let long_command = "x".repeat(4000);
        let mut lines = Vec::new();
        for index in 0..200 {
            lines.push(
                json!({"type": "checkpoint", "kind": "hook_run", "message": format!("hook {index}")}).to_string(),
            );
        }
        let tool = json!({
            "type": "effect", "createdAt": 1_i64, "updatedAt": 2_i64,
            "detail": {"kind": "shell", "display": {"settledMessage": long_command.clone()}},
            "state": {"status": "completed", "outputText": "done"},
        });
        lines.push(tool.to_string());
        std::fs::write(&path, lines.join("\n") + "\n").unwrap();
        let view = read(&path, 5, Executor::Vibe).unwrap();
        assert_eq!(view.hooks_hidden, 200);
        assert_eq!(view.events.len(), 1);
        let event = &view.events[0];
        assert_eq!(event.name, "bash");
        assert_eq!(event.summary.chars().count(), SUMMARY_LIMIT);
        assert!(event.summary.ends_with('…'));
        assert!(view.lines.last().unwrap().contains("..."));
    }
}
