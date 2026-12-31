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
    time::SystemTime,
};

/// Bounded read: events streams grow to multi-MB; the structured tail only needs the newest window.
const EVENT_TAIL_BYTES: u64 = 2 * 1024 * 1024;
const SUMMARY_LIMIT: usize = 240;
const DETAIL_LIMIT: usize = 2048;

fn one_line(text: &str) -> String {
    single_line(text, SUMMARY_LIMIT)
}

/// A bounded detail, or None when there is no text to show.
fn detail_of(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| bounded_detail(text, DETAIL_LIMIT))
}

/// The first non-empty trimmed line, if `text` has one.
fn first_line(text: &str) -> Option<&str> {
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TailEventKind {
    Tool,
    Think,
    Message,
    Todo,
    Error,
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

/// One codex event row: codex events never carry a duration.
fn codex_event(
    ts: Option<String>,
    kind: TailEventKind,
    name: impl Into<String>,
    summary: String,
    detail: Option<String>,
    status: Option<String>,
) -> Option<Parsed> {
    Some(Parsed::Event(TailEvent { ts, kind, name: name.into(), summary, detail, status, duration_ms: None }))
}

pub struct TailView {
    pub path: String,
    pub lines: Vec<String>,
    pub events: Vec<TailEvent>,
    pub hooks_hidden: usize,
}

/// Read the tail of `path`: the newest `count` raw lines (500-character capped, as before) plus
/// structured `events` parsed from complete JSON lines in the newest 2 MiB window. Hook
/// checkpoints and notices are counted in `hooks_hidden` rather than crowding out the last `count`
/// meaningful events. The 2 MiB window is enough for the structured events, but raw `lines` always
/// come from the full stream so a multi-MB log still returns every requested line.
pub fn read(path: &Path, count: usize, executor: Executor) -> Result<TailView, String> {
    let window = BoundedTail::read(path, EVENT_TAIL_BYTES)
        .map_err(|error| match error {
            ReadError::Missing => format!("tail: stream does not exist yet: {}", path.display()),
            ReadError::Io(error) => format!("tail: cannot read {}: {error}", path.display()),
        })?
        .unwrap_or_default();
    let text = window.text();
    let raw: Vec<&str> = text.lines().collect();
    let mut meaningful = Vec::new();
    let mut hooks_hidden = 0usize;
    for line in raw.iter() {
        let Ok(value) = serde_json::from_str::<Value>(line) else { continue };
        let Some(parsed) = parse_event(&value, executor) else { continue };
        match parsed {
            Parsed::Hook => hooks_hidden += 1,
            Parsed::Event(event) => meaningful.push(event),
        }
    }
    let events = meaningful.split_off(meaningful.len().saturating_sub(count));
    let lines = tail_lines(path, &raw, window.window_start, count)?;
    Ok(TailView { path: path.display().to_string(), lines, events, hooks_hidden })
}

/// Why a bounded read produced nothing: the file is not there, or reading it failed.
pub enum ReadError {
    Missing,
    Io(std::io::Error),
}

/// The newest `max_bytes` of a file. A window that starts mid-record drops that record; a window
/// landing exactly after a `\n` keeps its first record.
#[derive(Default)]
pub struct BoundedTail {
    content: Vec<u8>,
    pub window_start: u64,
    pub modified: Option<SystemTime>,
}

impl BoundedTail {
    /// `Ok(None)` for an empty file; a path that cannot be read as a file, a directory included,
    /// is the `Err` of the read itself.
    pub fn read(path: &Path, max_bytes: u64) -> Result<Option<Self>, ReadError> {
        Self::window(path, max_bytes, true)
    }

    /// The same window for a plain-text log, where a cut leading line is still text.
    pub fn read_text(path: &Path, max_bytes: u64) -> Result<Option<Self>, ReadError> {
        Self::window(path, max_bytes, false)
    }

    fn window(path: &Path, max_bytes: u64, whole_records: bool) -> Result<Option<Self>, ReadError> {
        let mut file = File::open(path).map_err(|error| match error.kind() {
            std::io::ErrorKind::NotFound => ReadError::Missing,
            _ => ReadError::Io(error),
        })?;
        let meta = file.metadata().map_err(ReadError::Io)?;
        if meta.len() == 0 {
            return Ok(None);
        }
        let window_start = meta.len().saturating_sub(max_bytes);
        let starts_at_line_boundary = if !whole_records || window_start == 0 {
            true
        } else {
            file.seek(SeekFrom::Start(window_start - 1)).map_err(ReadError::Io)?;
            let mut prev = [0u8; 1];
            file.read_exact(&mut prev).map_err(ReadError::Io)?;
            prev[0] == b'\n'
        };
        file.seek(SeekFrom::Start(window_start)).map_err(ReadError::Io)?;
        let mut content = Vec::new();
        file.take(max_bytes).read_to_end(&mut content).map_err(ReadError::Io)?;
        // Drop the partial first line only when the window starts mid-record; if the entire window
        // falls inside one unterminated record, clear it so callers reading raw lines read the file.
        if whole_records && !starts_at_line_boundary {
            if let Some(newline) = content.iter().position(|&byte| byte == b'\n') {
                content.drain(..=newline);
            } else {
                content.clear();
            }
        }
        Ok(Some(Self { content, window_start, modified: meta.modified().ok() }))
    }

    pub fn text(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.content)
    }

    /// Each newline-terminated line in the window that parses as JSON, in order.
    pub fn json_records(&self) -> impl Iterator<Item = Value> + '_ {
        self.content
            .split_inclusive(|&byte| byte == b'\n')
            .filter(|line| line.ends_with(b"\n"))
            .filter_map(|line| serde_json::from_slice(line).ok())
    }
}

/// The newest `count` raw lines, 500-character capped. The 2 MiB window answers whenever it covers
/// the whole file or already holds `count` complete lines; otherwise the full stream is read so
/// the exact last `count` lines still come back (including a single line longer than the window).
fn tail_lines(path: &Path, window: &[&str], window_start: u64, count: usize) -> Result<Vec<String>, String> {
    if window_start == 0 || window.len() >= count {
        return Ok(window
            .iter()
            .rev()
            .take(count)
            .map(|line| cap_line(line))
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect());
    }
    let bytes = std::fs::read(path).map_err(|error| format!("tail: cannot read {}: {error}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .rev()
        .take(count)
        .map(cap_line)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect())
}

/// One raw tail line, capped at 500 characters with the byte count of the cut suffix.
fn cap_line(line: &str) -> String {
    match line.char_indices().nth(500) {
        Some((cut, _)) => format!("{} ...[+{} bytes]", &line[..cut], line.len() - cut),
        None => line.to_owned(),
    }
}

/// One parsed stream line: either a display-safe event, or a hook line counted separately.
enum Parsed {
    Event(TailEvent),
    Hook,
}

fn parse_event(value: &Value, executor: Executor) -> Option<Parsed> {
    match executor {
        Executor::Codex => parse_codex(value).or_else(|| parse_generic(value)),
        Executor::Vibe => parse_vibe(value).or_else(|| parse_generic(value)),
        Executor::Agy => parse_agy(value).or_else(|| parse_generic(value)),
        Executor::Claude => parse_generic(value),
    }
}

fn parse_vibe(value: &Value) -> Option<Parsed> {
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
                todo_detail(input)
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
                summary: one_line(&summary),
                detail: tool_detail,
                status,
                duration_ms,
            };
            Some(Parsed::Event(event))
        }
        "reasoning" => {
            let summary = value
                .get("summary")
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
                .map(|text| text.to_owned())
                .or_else(|| value.get("text").and_then(Value::as_str).and_then(first_line).map(str::to_owned))
                .unwrap_or_else(|| "thinking".into());
            let detail = value.get("text").and_then(Value::as_str).map(|text| bounded_detail(text, DETAIL_LIMIT));
            let event = TailEvent {
                ts,
                kind: TailEventKind::Think,
                name: "thinking".into(),
                summary: one_line(&summary),
                detail,
                status: None,
                duration_ms,
            };
            Some(Parsed::Event(event))
        }
        "message" => {
            let role = value.get("role").and_then(Value::as_str).unwrap_or("message");
            let text = message_text(value.get("content"));
            let event = TailEvent {
                ts,
                kind: TailEventKind::Message,
                name: role.to_owned(),
                summary: one_line(first_line(&text).unwrap_or(role)),
                detail: detail_of(&text),
                status: None,
                duration_ms,
            };
            Some(Parsed::Event(event))
        }
        "checkpoint" | "notice" => {
            let message = value.get("message").and_then(Value::as_str).map(one_line).unwrap_or_else(|| kind.to_owned());
            let name = value
                .get("kind")
                .and_then(Value::as_str)
                .or_else(|| value.pointer("/detail/kind").and_then(Value::as_str))
                .unwrap_or(kind)
                .to_owned();
            if kind == "notice" || name == "hook_run" {
                return Some(Parsed::Hook);
            }
            Some(Parsed::Event(TailEvent {
                ts,
                kind: TailEventKind::Lifecycle,
                name,
                summary: message,
                detail: None,
                status: None,
                duration_ms,
            }))
        }
        _ => None,
    }
}

/// Vibe `todo` tool input rendered as checkbox lines; None when there is nothing to show.
fn todo_detail(input: Option<&Value>) -> Option<String> {
    let todos = input.and_then(|input| input.get("todos")).and_then(Value::as_array)?;
    let rendered: Vec<String> = todos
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
        .collect();
    (!rendered.is_empty()).then(|| rendered.join("\n"))
}

fn parse_codex(value: &Value) -> Option<Parsed> {
    let kind = value.get("type").and_then(Value::as_str)?;
    let ts = timestamp(value);
    match kind {
        "thread.started" => {
            codex_event(ts, TailEventKind::Lifecycle, "thread_started", "thread started".into(), None, None)
        }
        "turn.started" => codex_event(ts, TailEventKind::Lifecycle, "turn_started", "turn started".into(), None, None),
        "turn.completed" => {
            codex_event(ts, TailEventKind::Lifecycle, "turn_completed", "turn completed".into(), None, None)
        }
        "turn.failed" => {
            let message = value.pointer("/error/message").and_then(Value::as_str).unwrap_or("turn failed");
            codex_event(ts, TailEventKind::Lifecycle, "turn_failed", one_line(message), None, Some("error".into()))
        }
        "error" => {
            let message = value.get("message").and_then(Value::as_str).unwrap_or("error");
            codex_event(ts, TailEventKind::Error, "error", one_line(message), None, Some("error".into()))
        }
        "item.started" | "item.updated" | "item.completed" => {
            let item = value.get("item")?;
            let item_kind = item.get("type").and_then(Value::as_str).unwrap_or("item");
            let status = Some(if kind == "item.completed" { "ok".to_owned() } else { "running".to_owned() });
            match item_kind {
                "command_execution" => {
                    let command = item.get("command").and_then(Value::as_str).unwrap_or("");
                    let text = if command.is_empty() { "command_execution".to_owned() } else { one_line(command) };
                    let output = item.get("aggregated_output").and_then(Value::as_str).filter(|text| !text.is_empty());
                    let detail = match (output, command.is_empty()) {
                        (Some(output), false) => Some(bounded_detail(&format!("{command}\n{output}"), DETAIL_LIMIT)),
                        (Some(output), true) => Some(bounded_detail(output, DETAIL_LIMIT)),
                        (None, false) => Some(bounded_detail(command, DETAIL_LIMIT)),
                        (None, true) => None,
                    };
                    let exit_failed = item.get("exit_code").and_then(Value::as_i64).is_some_and(|code| code != 0);
                    codex_event(
                        ts,
                        TailEventKind::Tool,
                        "command",
                        text,
                        detail,
                        exit_failed.then(|| "error".to_owned()).or(status),
                    )
                }
                "mcp_tool_call" => {
                    let server = item.get("server").and_then(Value::as_str).unwrap_or("");
                    let tool = item.get("tool").and_then(Value::as_str).unwrap_or("tool");
                    let label = if server.is_empty() { tool.to_owned() } else { format!("{server}.{tool}") };
                    let detail = item
                        .get("arguments")
                        .filter(|value| !value.is_null())
                        .map(|args| bounded_detail(&args.to_string(), DETAIL_LIMIT));
                    let failed = item.get("error").is_some_and(|error| !error.is_null());
                    codex_event(
                        ts,
                        TailEventKind::Tool,
                        label.clone(),
                        one_line(&label),
                        detail,
                        failed.then(|| "error".to_owned()).or(status),
                    )
                }
                "tool_call" => {
                    let tool = item.get("tool").and_then(Value::as_str).unwrap_or("tool");
                    codex_event(ts, TailEventKind::Tool, tool, one_line(tool), None, status)
                }
                // A reasoning or agent message row: its first non-empty line is the summary and its
                // whole text is the detail.
                "reasoning" | "agent_message" => {
                    let (kind, name, fallback) = if item_kind == "reasoning" {
                        (TailEventKind::Think, "thinking", "thinking")
                    } else {
                        (TailEventKind::Message, "assistant", "assistant")
                    };
                    let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                    codex_event(ts, kind, name, one_line(first_line(text).unwrap_or(fallback)), detail_of(text), None)
                }
                "error" => {
                    let message = item.get("message").and_then(Value::as_str).unwrap_or("error");
                    codex_event(ts, TailEventKind::Error, "error", one_line(message), None, Some("error".into()))
                }
                other => codex_event(ts, TailEventKind::Tool, other, one_line(other), None, status),
            }
        }
        _ => None,
    }
}

fn parse_agy(value: &Value) -> Option<Parsed> {
    let event = value.get("event").and_then(Value::as_str)?;
    let ts = value.get("timestamp").and_then(Value::as_str).map(|text| text.to_owned());
    match event {
        "init" => Some(Parsed::Event(TailEvent {
            ts,
            kind: TailEventKind::Lifecycle,
            name: "init".into(),
            summary: "session initialized".into(),
            detail: value.get("conversation_id").and_then(Value::as_str).map(str::to_owned),
            status: None,
            duration_ms: None,
        })),
        "step_update" => {
            // Captured Agy streams nest step metadata under `.step_update`.
            let step = value.get("step_update").unwrap_or(value);
            let step_type =
                step.get("step_type").or_else(|| step.get("step")).and_then(Value::as_str).unwrap_or("step_update");
            let tool_info = step.get("tool_info");
            let tool =
                step.get("tool_name").or_else(|| tool_info.and_then(|info| info.get("name"))).and_then(Value::as_str);
            let state = step.get("state").and_then(Value::as_str);
            let tool_error = tool_info
                .and_then(|info| info.pointer("/error/message"))
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty());
            let tool_param = tool_info.and_then(|info| info.get("parameters")).and_then(|params| {
                params
                    .get("CommandLine")
                    .or_else(|| params.get("Path"))
                    .or_else(|| params.get("path"))
                    .or_else(|| params.get("query"))
                    .and_then(Value::as_str)
            });
            let tool_output = tool_info
                .and_then(|info| info.get("output"))
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty());
            let status = state.and_then(|s| match s {
                "ACTIVE" | "RUNNING" => Some("running".to_owned()),
                "DONE" | "COMPLETED" => Some("ok".to_owned()),
                "ERROR" | "FAILED" => Some("error".to_owned()),
                _ => None,
            });
            let duration_ms = step
                .get("duration_seconds")
                .and_then(Value::as_f64)
                .filter(|secs| secs.is_finite() && *secs >= 0.0)
                .map(|secs| (secs * 1000.0).round() as u64);
            let (kind, name) = if tool_error.is_some() || status.as_deref() == Some("error") {
                (TailEventKind::Error, tool.unwrap_or(step_type).to_owned())
            } else if step_type == "tool" || tool.is_some() {
                (TailEventKind::Tool, tool.unwrap_or(step_type).to_owned())
            } else if step_type == "agent_response" {
                (TailEventKind::Message, "assistant".to_owned())
            } else {
                (TailEventKind::Lifecycle, step_type.to_owned())
            };
            let summary = tool_error
                .or(tool_param)
                .or_else(|| {
                    step.get("title")
                        .or_else(|| step.get("message"))
                        .or_else(|| step.get("content"))
                        .and_then(Value::as_str)
                })
                .map(|text| single_line(text, SUMMARY_LIMIT))
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| single_line(&name, SUMMARY_LIMIT));
            let detail = tool_error.or(tool_output).map(|text| bounded_detail(text, DETAIL_LIMIT));
            Some(Parsed::Event(TailEvent { ts, kind, name, summary, detail, status, duration_ms }))
        }
        "result" => {
            // Agy nests the outcome under `.result.{status,error,response,denied_actions}`,
            // matching `vendor/ai-skills/agy-review/scripts/status_agy.sh`.
            let result = value.get("result");
            let status_text = result.and_then(|result| result.get("status")).and_then(Value::as_str);
            let error = result
                .and_then(|result| result.get("error"))
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty());
            let response = result
                .and_then(|result| result.get("response"))
                .and_then(Value::as_str)
                .filter(|text| !text.trim().is_empty());
            let denied_items = result.and_then(|result| result.get("denied_actions")).and_then(Value::as_array);
            let has_denied = denied_items.is_some_and(|items| !items.is_empty());
            let denied: Vec<&str> = denied_items
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| {
                            item.get("display_name")
                                .or_else(|| item.get("action"))
                                .and_then(Value::as_str)
                                .or_else(|| item.as_str())
                        })
                        .collect()
                })
                .unwrap_or_default();
            // A successful result is one with an ok status, a response and no refusal or error;
            // everything else reports an error, so one bool decides kind and status together.
            let succeeded = status_text.is_some_and(|s| s.eq_ignore_ascii_case("success"))
                && response.is_some()
                && !has_denied
                && error.is_none();
            let denied_summary = has_denied.then(|| {
                if denied.is_empty() {
                    "denied actions".to_string()
                } else {
                    format!("denied actions: {}", denied.join(", "))
                }
            });
            let summary = error
                .or(denied_summary.as_deref())
                .or_else(|| {
                    (status_text.is_some_and(|s| s.eq_ignore_ascii_case("success"))
                        && response.is_none()
                        && !has_denied)
                        .then_some("empty response")
                })
                .or_else(|| response.and_then(first_line))
                .or(status_text)
                .unwrap_or("result");
            let duration_ms = result
                .and_then(|result| result.get("duration_seconds"))
                .and_then(Value::as_f64)
                .filter(|secs| secs.is_finite() && *secs >= 0.0)
                .map(|secs| (secs * 1000.0).round() as u64);
            let (kind, status) = if succeeded {
                (TailEventKind::Lifecycle, status_text.map(|_| "ok".to_owned()))
            } else {
                (TailEventKind::Error, Some("error".to_owned()))
            };
            Some(Parsed::Event(TailEvent {
                ts,
                kind,
                name: "result".into(),
                summary: one_line(summary),
                detail: response.or(denied_summary.as_deref()).map(|text| bounded_detail(text, DETAIL_LIMIT)),
                status,
                duration_ms,
            }))
        }
        _ => None,
    }
}

/// Fallback for unrecognized shapes: keep a lifecycle row instead of failing the tail.
fn parse_generic(value: &Value) -> Option<Parsed> {
    let name = value
        .get("type")
        .and_then(Value::as_str)
        .or_else(|| value.get("event").and_then(Value::as_str))
        .or_else(|| value.get("kind").and_then(Value::as_str))?;
    let summary = value
        .get("message")
        .or_else(|| value.get("title"))
        .and_then(Value::as_str)
        .map(one_line)
        .unwrap_or_else(|| one_line(name));
    let ts = timestamp(value);
    Some(Parsed::Event(TailEvent {
        ts,
        kind: TailEventKind::Lifecycle,
        name: name.to_owned(),
        summary,
        detail: None,
        status: None,
        duration_ms: updated_duration(value),
    }))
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

    /// Parse one stream line and require a display-safe event (never a hook line).
    fn parse(value: Value, executor: Executor) -> TailEvent {
        match parse_event(&value, executor) {
            Some(Parsed::Event(event)) => event,
            Some(Parsed::Hook) => panic!("expected an event, got a hook line"),
            None => panic!("expected an event, got none"),
        }
    }

    fn parse_hook(value: Value, executor: Executor) -> bool {
        matches!(parse_event(&value, executor), Some(Parsed::Hook))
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
        let parsed = parse(event, Executor::Vibe);
        assert_eq!(parsed.kind, TailEventKind::Tool);
        assert_eq!(parsed.name, "read_file");
        assert_eq!(parsed.summary, "src/main.rs");
        assert_eq!(parsed.status.as_deref(), Some("ok"));
        assert_eq!(parsed.duration_ms, Some(472));
        assert_eq!(parsed.detail.as_deref(), Some("fn main() {}"));
        assert!(parsed.ts.as_deref().unwrap().ends_with('Z'));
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
    fn vibe_hooks_and_notices_are_counted_never_emitted() {
        let checkpoint = json!({
            "type": "checkpoint", "kind": "hook_run", "message": "Hook builtin:session_start_context continued",
        });
        let notice = json!({
            "type": "notice", "level": "info", "message": "Running hooks", "detail": {"kind": "hook_run_started"},
        });
        for raw in [checkpoint, notice] {
            assert!(parse_hook(raw, Executor::Vibe));
        }
        // A non-hook checkpoint stays a lifecycle event.
        let lifecycle = json!({"type": "checkpoint", "kind": "session_saved", "message": "session saved"});
        let parsed = parse(lifecycle, Executor::Vibe);
        assert_eq!(parsed.kind, TailEventKind::Lifecycle);
        assert_eq!(parsed.name, "session_saved");
    }

    #[test]
    fn agy_result_reads_the_nested_result_object() {
        let success = json!({
            "event": "result", "timestamp": "2026-12-29T10:00:00Z",
            "result": {"status": "SUCCESS", "response": "first line\nrest of report", "error": null},
        });
        let parsed = parse(success, Executor::Agy);
        assert_eq!(parsed.kind, TailEventKind::Lifecycle);
        assert_eq!(parsed.name, "result");
        assert_eq!(parsed.summary, "first line");
        assert_eq!(parsed.detail.as_deref(), Some("first line\nrest of report"));
        assert_eq!(parsed.status.as_deref(), Some("ok"));
        // An error result surfaces the nested error text and an error status.
        let failure = json!({
            "event": "result",
            "result": {"status": "ERROR", "error": "interrupted", "response": null},
        });
        let parsed = parse(failure, Executor::Agy);
        assert_eq!(parsed.summary, "interrupted");
        assert_eq!(parsed.status.as_deref(), Some("error"));
        assert_eq!(parsed.detail, None);
    }

    #[test]
    fn vibe_reasoning_and_todo_detail_are_bounded_and_single_line() {
        let reasoning = json!({
            "type": "reasoning", "text": "first line\nsecond line", "summary": [],
        });
        let parsed = parse(reasoning, Executor::Vibe);
        assert_eq!(parsed.kind, TailEventKind::Think);
        assert_eq!(parsed.name, "thinking");
        assert_eq!(parsed.summary, "first line");
        assert_eq!(parsed.detail.as_deref(), Some("first line\nsecond line"));
        let message = json!({
            "type": "message", "role": "assistant", "content": [{"type": "text", "text": "Header\n\nBody"}],
        });
        let parsed = parse(message, Executor::Vibe);
        assert_eq!(parsed.kind, TailEventKind::Message);
        assert_eq!(parsed.name, "assistant");
        assert_eq!(parsed.summary, "Header");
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
        let parsed = parse(event, Executor::Codex);
        assert_eq!(parsed.kind, TailEventKind::Tool);
        assert_eq!(parsed.name, "command");
        assert_eq!(parsed.summary, "cargo test");
        assert_eq!(parsed.status.as_deref(), Some("error"));
        assert!(parsed.detail.as_deref().unwrap().contains("cargo test"));
        assert!(parsed.detail.as_deref().unwrap().contains("ok"));
        let started = json!({
            "type": "item.started",
            "item": {"id": "item_2", "type": "command_execution", "command": "sleep 1", "status": "in_progress"},
        });
        let parsed = parse(started, Executor::Codex);
        assert_eq!(parsed.status.as_deref(), Some("running"));
    }

    #[test]
    fn structured_window_starting_on_exact_record_boundary_keeps_first_event() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("events.jsonl");
        let first = json!({"type": "turn.started"}).to_string();
        let pad_len =
            (EVENT_TAIL_BYTES as usize) - (first.len() + 1) - (json!({"type": "turn.completed"}).to_string().len() + 1);
        let filler = format!("{}\n", "x".repeat(pad_len.saturating_sub(1)));
        let second = json!({"type": "turn.completed"}).to_string();
        // Prefix ending in `\n` pushes the file past 2 MiB so window_start lands right after `\n`.
        let mut body = format!("{}\n", "p".repeat(128));
        body.push_str(&first);
        body.push('\n');
        body.push_str(&filler);
        body.push_str(&second);
        body.push('\n');
        assert_eq!(body.len() - (129), EVENT_TAIL_BYTES as usize);
        std::fs::write(&path, &body).unwrap();
        let view = read(&path, 10, Executor::Codex).unwrap();
        let names: Vec<&str> = view.events.iter().map(|event| event.name.as_str()).collect();
        assert_eq!(names, vec!["turn_started", "turn_completed"], "{:?}", view.events);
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

    #[test]
    fn a_directory_path_fails_the_read_instead_of_reading_as_empty() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("dir");
        std::fs::create_dir(&path).unwrap();
        assert!(matches!(BoundedTail::read(&path, 1024), Err(ReadError::Io(_))));
        assert!(matches!(BoundedTail::read_text(&path, 1024), Err(ReadError::Io(_))));
    }
}
