//! Structured failure classification for a terminal `failed`/`stopped` observation, read from
//! the current attempt's bounded artifacts only: `out{suffix}/export.json` and the 64 KiB tail of
//! `stderr{suffix}.log` (never the multi-MB event stream). Rate-limit classification and its
//! bounded retry hint live here too, so `failure.class == RateLimited`, `rate_limited: Some(true)`
//! and `retry_after_seconds` are always derived from one place.

use crate::{
    domain::{FailureClass, FailureDetail, Intent, Launch, State},
    text::single_line,
};
use std::fs::File;
use std::{
    io::{Read, Seek, SeekFrom},
    path::Path,
};

const SUMMARY_LIMIT: usize = 200;
const READ_BYTES: u64 = 64 * 1024;
/// A parsed wait hint, never a zero delay and never a promise longer than five minutes.
const WAIT_HINT_SECONDS: std::ops::RangeInclusive<u64> = 1..=300;
const RESET_STAMP_LEAD: &str = "limit resets at:";
const RETRY_AFTER_LEAD: &str = "retry-after:";
/// Rate-limit phrases specific enough that a bare status number never matches them.
const RATE_LIMIT_PHRASES: &[&str] = &["rate_limit_exceeded", "rate limit exceeded", "too many requests"];
const RATE_LIMIT_STATUS_PREFIXES: &[&str] = &["http 429", "http status 429", "status code 429"];
/// macOS Keychain notice printed by Vibe on every start; never the failure itself.
const KEYCHAIN_BOILERPLATE: &str = "Reading API keys from the macOS Keychain";

/// Classify a terminal observation's failure from the current attempt's own artifacts.
pub fn classify(run: &Launch, dir: &Path, suffix: &str, observed_state: State, evidence: &str) -> FailureDetail {
    let export = std::fs::read(dir.join(format!("out{suffix}/export.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let error_message = export
        .as_ref()
        .and_then(|json| json.pointer("/error/message"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
        .filter(|message| !message.trim().is_empty())
        .or_else(|| match run {
            Launch::Failed { error, .. } => Some(error.message.clone()).filter(|message| !message.trim().is_empty()),
            _ => None,
        });
    let stderr = read_bounded(&dir.join(format!("stderr{suffix}.log")));
    let texts: Vec<&str> = error_message.iter().map(String::as_str).chain(stderr.iter().map(String::as_str)).collect();
    let status = texts.iter().find_map(|text| http_status(text));
    let retry_after = texts.iter().find_map(|text| retry_after_header(text)).or_else(|| reset_hint(&texts));
    let outcome = export.as_ref().and_then(|json| json.get("outcome")).and_then(|value| value.as_str());
    let stop_reason = export.as_ref().and_then(|json| json.get("stop_reason")).and_then(|value| value.as_str());
    let error_code = export
        .as_ref()
        .and_then(|json| json.pointer("/error/code"))
        .and_then(|code| code.as_str())
        .filter(|code| !code.is_empty());
    let rate_limited = texts.iter().any(|text| mentions_rate_limit(text));
    let meaningful = error_message.is_some() || stderr.as_deref().and_then(stderr_summary).is_some();
    let terminated_intent = matches!(run, Launch::Launched { intent: Intent::Stopped | Intent::StopSent { .. }, .. });
    let adapter_reported_failed = evidence
        .lines()
        .any(|line| line.strip_prefix("verdict: ").and_then(|v| v.split_whitespace().next()) == Some("FAILED"));
    let class = classify_class(Classify {
        outcome,
        stop_reason,
        error_code,
        rate_limited,
        status,
        terminated_intent,
        observed_stopped: observed_state == State::Stopped,
        meaningful,
        adapter_reported_failed,
        launch_failed: matches!(run, Launch::Failed { .. }),
    });
    let summary = failure_summary(error_message.as_deref(), stderr.as_deref(), outcome, &class);
    FailureDetail {
        class,
        retryable: retryable(class, status),
        http_status: status,
        retry_after_seconds: matches!(class, FailureClass::RateLimited).then_some(retry_after).flatten(),
        summary,
    }
}

/// Classify a busy-lock terminal snapshot from the already-recorded `Launch` alone, without
/// reading mutable attempt artifacts outside `run.lock`.
pub fn classify_recorded(run: &Launch, fallback_evidence: &str) -> FailureDetail {
    match run {
        Launch::Failed { error, .. } => {
            let msg = (!error.message.trim().is_empty()).then_some(error.message.as_str());
            let texts: Vec<&str> = msg.into_iter().collect();
            let status = texts.iter().find_map(|text| http_status(text));
            let retry_after = texts.iter().find_map(|text| retry_after_header(text)).or_else(|| reset_hint(&texts));
            let rate_limited = texts.iter().any(|text| mentions_rate_limit(text));
            let class = classify_class(Classify {
                outcome: None,
                stop_reason: None,
                error_code: None,
                rate_limited,
                status,
                terminated_intent: false,
                observed_stopped: false,
                meaningful: msg.is_some(),
                adapter_reported_failed: false,
                launch_failed: true,
            });
            let summary = msg
                .map(|text| single_line(text, SUMMARY_LIMIT))
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| single_line(fallback_evidence, SUMMARY_LIMIT));
            FailureDetail {
                class,
                retryable: retryable(class, status),
                http_status: status,
                retry_after_seconds: matches!(class, FailureClass::RateLimited).then_some(retry_after).flatten(),
                summary,
            }
        }
        Launch::Launched { intent: Intent::Stopped | Intent::StopSent { .. }, .. } => FailureDetail {
            class: FailureClass::Terminated,
            retryable: false,
            http_status: None,
            retry_after_seconds: None,
            summary: single_line(fallback_evidence, SUMMARY_LIMIT),
        },
        _ => FailureDetail {
            class: FailureClass::Unknown,
            retryable: false,
            http_status: None,
            retry_after_seconds: None,
            summary: single_line(fallback_evidence, SUMMARY_LIMIT),
        },
    }
}

/// Only a rate limit or a provider error carrying a retryable HTTP status (5xx) is retryable;
/// an HTTP 429 is always a rate limit already, and terminated, usage, timeout and launch
/// failures never are.
fn retryable(class: FailureClass, status: Option<u16>) -> bool {
    matches!(class, FailureClass::RateLimited)
        || (matches!(class, FailureClass::ProviderError) && matches!(status, Some(500 | 502 | 503 | 504)))
}

struct Classify<'a> {
    outcome: Option<&'a str>,
    stop_reason: Option<&'a str>,
    error_code: Option<&'a str>,
    rate_limited: bool,
    status: Option<u16>,
    /// The recorded launch intent says herder stopped this worker (typed, never stderr text).
    terminated_intent: bool,
    /// The executor status adapter explicitly observed a stopped state (e.g. Agy interrupted).
    observed_stopped: bool,
    /// Any producer-side error evidence beyond Vibe's unconditional Keychain boilerplate.
    meaningful: bool,
    /// The status adapter reported an explicit `verdict: FAILED` (e.g. Codex `turn.failed`)
    /// rather than `verdict: DIED` (missing result / process death).
    adapter_reported_failed: bool,
    launch_failed: bool,
}

fn classify_class(signals: Classify) -> FailureClass {
    // Explicit non-retryable terminal outcomes win over any transient rate-limit or HTTP error
    // line left earlier in the artifacts: an old 429/500 never reclassifies a stopped,
    // timed-out or usage-error run as retryable.
    match signals.outcome {
        Some("terminated" | "turn_limit" | "token_limit" | "price_limit" | "length") => {
            return FailureClass::Terminated;
        }
        Some("deadline" | "time_limit") => return FailureClass::Timeout,
        Some("usage_error" | "config_error") => return FailureClass::UsageError,
        _ => {}
    }
    if signals.terminated_intent || signals.observed_stopped {
        return FailureClass::Terminated;
    }
    if signals.rate_limited {
        return FailureClass::RateLimited;
    }
    if signals.stop_reason == Some("interrupted") {
        return FailureClass::Terminated;
    }
    if signals.status.is_some()
        || signals.error_code.is_some()
        || matches!(signals.outcome, Some("infrastructure_failure" | "error"))
    {
        return FailureClass::ProviderError;
    }
    if signals.launch_failed {
        return FailureClass::LaunchFailed;
    }
    // A launched worker that exited without an explicit FAILED verdict, export outcome, or
    // error evidence died without reporting; an explicitly reported failure without finer
    // cause (e.g. Codex turn.failed with empty stderr) stays `unknown`.
    if signals.outcome.is_none() && !signals.meaningful && !signals.adapter_reported_failed {
        return FailureClass::ProcessDied;
    }
    FailureClass::Unknown
}

fn failure_summary(
    error_message: Option<&str>,
    stderr: Option<&str>,
    outcome: Option<&str>,
    class: &FailureClass,
) -> String {
    let from_message = error_message.map(|text| single_line(text, SUMMARY_LIMIT)).filter(|text| !text.is_empty());
    let from_stderr = stderr.and_then(stderr_summary);
    from_message
        .or(from_stderr)
        .or_else(|| outcome.map(|outcome| single_line(&format!("outcome {outcome}"), SUMMARY_LIMIT)))
        .unwrap_or_else(|| class.as_str().to_owned())
}

/// Last non-empty meaningful line of the stderr tail, skipping Vibe's Keychain boilerplate and the
/// rate-limit wait hints (which are carried structurally instead).
fn stderr_summary(stderr: &str) -> Option<String> {
    stderr
        .lines()
        .rev()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .find(|line| {
            let lowered = line.to_ascii_lowercase();
            !line.contains(KEYCHAIN_BOILERPLATE)
                && !lowered.contains(RETRY_AFTER_LEAD)
                && !lowered.contains(RESET_STAMP_LEAD)
        })
        .map(|line| single_line(line, SUMMARY_LIMIT))
        .filter(|line| !line.is_empty())
}

/// Extract the rightmost explicit HTTP error status (4xx/5xx) from a strict phrase on the newest
/// matching line; a bare or longer number (`HTTP status 4290`) and non-error statuses (`HTTP 200`)
/// never match.
pub fn http_status(text: &str) -> Option<u16> {
    text.lines().rev().find_map(line_status)
}

fn line_status(line: &str) -> Option<u16> {
    let lowered = line.to_ascii_lowercase();
    let mut rightmost: Option<(usize, u16)> = None;
    for prefix in ["http status ", "status code ", "http "] {
        for (at, _) in lowered.match_indices(prefix) {
            let rest = &lowered[at + prefix.len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if digits.len() != 3 {
                continue;
            }
            let Ok(status) = digits.parse::<u16>() else { continue };
            if (400..=599).contains(&status) && rightmost.is_none_or(|(best, _)| at > best) {
                rightmost = Some((at, status));
            }
        }
    }
    rightmost.map(|(_, status)| status)
}

fn mentions_rate_limit(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    if RATE_LIMIT_PHRASES.iter().any(|phrase| lowered.contains(phrase)) {
        return true;
    }
    // The three strict 429 prefixes already carry the phrase boundary, so a bare or longer
    // number (`status code 4291`) never matches.
    RATE_LIMIT_STATUS_PREFIXES.iter().any(|prefix| {
        lowered
            .match_indices(prefix)
            .any(|(at, _)| lowered[at + prefix.len()..].chars().next().is_none_or(|next| !next.is_ascii_digit()))
    })
}

/// An explicit `retry-after: <N>` header, the most precise wait hint available; the newest wins.
fn retry_after_header(text: &str) -> Option<u64> {
    text.lines().rev().find_map(|line| {
        let at = line.to_ascii_lowercase().find(RETRY_AFTER_LEAD)? + RETRY_AFTER_LEAD.len();
        let digits: String = line[at..].trim_start().chars().take_while(char::is_ascii_digit).collect();
        digits.parse().ok().map(bounded_delay)
    })
}

/// Wait hint from a `Limit resets at: YYYY-MM-DD HH:MM:SS UTC` line, clamped to bounds.
fn reset_hint(evidence: &[&str]) -> Option<u64> {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    evidence.iter().rev().find_map(|text| {
        text.lines().rev().find_map(|line| {
            let at = line.to_ascii_lowercase().find(RESET_STAMP_LEAD)? + RESET_STAMP_LEAD.len();
            let delay = parse_utc_stamp(&line[at..])?.max(0).unsigned_abs().saturating_sub(now);
            Some(bounded_delay(delay))
        })
    })
}

fn bounded_delay(seconds: u64) -> u64 {
    seconds.clamp(*WAIT_HINT_SECONDS.start(), *WAIT_HINT_SECONDS.end())
}

/// Parse a leading `yyyy-mm-dd hh:mm:ss` followed by whitespace and the zone `utc` (any case).
fn parse_utc_stamp(stamp: &str) -> Option<i64> {
    let stamp = stamp.trim_start();
    let bytes = stamp.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b' '
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let digits: String = stamp.get(..19)?.to_owned();
    let rest = stamp.get(19..)?.trim_start();
    let zone = rest.get(..3)?;
    if !zone.eq_ignore_ascii_case("utc") {
        return None;
    }
    if rest.get(3..).and_then(|tail| tail.chars().next()).is_some_and(char::is_alphanumeric) {
        return None;
    }
    let field = |range: std::ops::Range<usize>| digits.get(range)?.parse::<u32>().ok();
    let date = time::Date::from_calendar_date(
        i32::try_from(field(0..4)?).ok()?,
        time::Month::try_from(u8::try_from(field(5..7)?).ok()?).ok()?,
        u8::try_from(field(8..10)?).ok()?,
    )
    .ok()?;
    let clock = time::Time::from_hms(
        u8::try_from(field(11..13)?).ok()?,
        u8::try_from(field(14..16)?).ok()?,
        u8::try_from(field(17..19)?).ok()?,
    )
    .ok()?;
    Some(date.with_time(clock).assume_utc().unix_timestamp())
}

fn read_bounded(path: &Path) -> Option<String> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if len > READ_BYTES {
        file.seek(SeekFrom::Start(len - READ_BYTES)).ok()?;
    }
    let mut bytes = Vec::new();
    file.take(READ_BYTES).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_status_matches_only_strict_error_phrases_on_the_newest_matching_line() {
        assert_eq!(http_status("failed with HTTP status 500: litellm"), Some(500));
        assert_eq!(http_status("provider returned HTTP 429"), Some(429));
        assert_eq!(http_status("upstream status code 503 then retry"), Some(503));
        assert_eq!(http_status("HTTP status 4290"), None);
        assert_eq!(http_status("status code 4291"), None);
        assert_eq!(http_status("worker exited after 4290ms on pid 429"), None);
        // Only HTTP error statuses count: a happy 2xx or a redirect never becomes an http_status.
        assert_eq!(http_status("http 101"), None);
        assert_eq!(http_status("HTTP 200 OK"), None);
        // The newest matching line wins, and the rightmost phrase on that line wins.
        assert_eq!(http_status("earlier HTTP 200 then HTTP 500"), Some(500));
        assert_eq!(http_status("HTTP 200\nHTTP status 500"), Some(500));
        assert_eq!(http_status("HTTP 500\nHTTP 200\nretrying"), Some(500));
        assert_eq!(http_status("http status 503 then http 429"), Some(429));
    }

    #[test]
    fn classification_marks_only_rate_limited_and_five_xx_provider_errors_retryable() {
        let class = |outcome, stop_reason, error_code, status, rate_limited, launch_failed, adapter_reported_failed| {
            classify_class(Classify {
                outcome,
                stop_reason,
                error_code,
                rate_limited,
                status,
                terminated_intent: false,
                observed_stopped: false,
                meaningful: false,
                adapter_reported_failed,
                launch_failed,
            })
        };
        assert_eq!(class(Some("error"), None, None, Some(429), true, false, false), FailureClass::RateLimited);
        assert_eq!(
            class(Some("infrastructure_failure"), None, None, Some(500), false, false, false),
            FailureClass::ProviderError
        );
        assert_eq!(
            class(Some("infrastructure_failure"), None, Some("backend_error"), None, false, false, false),
            FailureClass::ProviderError
        );
        assert_eq!(
            class(Some("terminated"), Some("interrupted"), None, None, false, false, false),
            FailureClass::Terminated
        );
        assert_eq!(class(None, Some("interrupted"), None, None, false, false, false), FailureClass::Terminated);
        assert_eq!(class(Some("usage_error"), None, None, None, false, false, false), FailureClass::UsageError);
        assert_eq!(class(Some("deadline"), None, None, None, false, false, false), FailureClass::Timeout);
        assert_eq!(class(None, None, None, None, false, true, false), FailureClass::LaunchFailed);
        assert_eq!(class(None, None, None, None, false, false, false), FailureClass::ProcessDied);
        assert_eq!(class(None, None, None, None, false, false, true), FailureClass::Unknown);
        assert_eq!(class(Some("weird_future_outcome"), None, None, None, false, false, false), FailureClass::Unknown);
    }

    #[test]
    fn explicit_terminal_outcomes_beat_an_earlier_rate_limit_or_http_error() {
        let class = |outcome, terminated_intent, observed_stopped, rate_limited, status| {
            classify_class(Classify {
                outcome,
                stop_reason: None,
                error_code: None,
                rate_limited,
                status,
                terminated_intent,
                observed_stopped,
                meaningful: false,
                adapter_reported_failed: false,
                launch_failed: false,
            })
        };
        // An earlier transient 429/500 in stderr never reclassifies a terminal outcome.
        for outcome in ["terminated", "deadline", "time_limit", "usage_error", "config_error"] {
            let expected = match outcome {
                "terminated" => FailureClass::Terminated,
                "deadline" | "time_limit" => FailureClass::Timeout,
                _ => FailureClass::UsageError,
            };
            assert_eq!(class(Some(outcome), false, false, true, Some(429)), expected, "{outcome}");
            assert_eq!(class(Some(outcome), true, true, true, Some(500)), expected, "{outcome}");
        }
        // A typed stop intent or executor-confirmed stop wins even when export has no outcome.
        assert_eq!(class(None, true, false, true, Some(429)), FailureClass::Terminated);
        assert_eq!(class(None, true, false, false, Some(500)), FailureClass::Terminated);
        assert_eq!(class(None, false, true, true, Some(429)), FailureClass::Terminated);
        assert_eq!(class(None, false, true, false, None), FailureClass::Terminated);
        // An explicit export outcome stays primary over the recorded or observed stop.
        assert_eq!(class(Some("deadline"), true, true, true, Some(429)), FailureClass::Timeout);
    }

    #[test]
    fn retryable_is_never_true_for_terminated_usage_timeout_or_launch_failed() {
        for class in [
            FailureClass::Terminated,
            FailureClass::UsageError,
            FailureClass::Timeout,
            FailureClass::LaunchFailed,
            FailureClass::ProcessDied,
            FailureClass::Unknown,
        ] {
            for status in [None, Some(400), Some(429), Some(500), Some(503)] {
                assert!(!retryable(class, status), "{class:?} with {status:?} must not be retryable");
            }
        }
        assert!(retryable(FailureClass::RateLimited, None));
        assert!(retryable(FailureClass::RateLimited, Some(429)));
        for status in [500, 502, 503, 504] {
            assert!(retryable(FailureClass::ProviderError, Some(status)), "{status} should be retryable");
        }
        for status in [None, Some(400), Some(401), Some(404), Some(429), Some(501)] {
            assert!(!retryable(FailureClass::ProviderError, status), "{status:?} must not be retryable");
        }
    }

    #[test]
    fn stderr_summary_skips_keychain_boilerplate_and_rate_limit_hints() {
        let stderr = "Reading API keys from the macOS Keychain (set them as environment variables to skip this)\nfatal: provider rejected request\n";
        assert_eq!(stderr_summary(stderr).as_deref(), Some("fatal: provider rejected request"));
        let only_boilerplate = "Reading API keys from the macOS Keychain\n";
        assert_eq!(stderr_summary(only_boilerplate), None);
        // Both wait-hint shapes are carried structurally, so neither becomes the summary.
        for hint in ["retry-after: 45", "Limit resets at: 2026-01-01 00:00:00 UTC"] {
            let stderr = format!("fatal: provider rejected request\n{hint}\n");
            assert_eq!(stderr_summary(&stderr).as_deref(), Some("fatal: provider rejected request"), "{hint}");
        }
    }
}
