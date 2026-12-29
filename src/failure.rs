//! Structured failure classification for a terminal `failed`/`stopped` observation, read from
//! the current attempt's bounded artifacts only: `out{suffix}/export.json` and the 64 KiB tail of
//! `stderr{suffix}.log` (never the multi-MB event stream). Rate-limit classification and its
//! bounded retry hint live here too, so `failure.class == RateLimited`, `rate_limited: Some(true)`
//! and `retry_after_seconds` are always derived from one place.

use crate::{
    domain::{FailureClass, FailureDetail, Launch},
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
pub fn classify(run: &Launch, dir: &Path, suffix: &str) -> FailureDetail {
    let export = std::fs::read(dir.join(format!("out{suffix}/export.json")))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok());
    let error_message = export
        .as_ref()
        .and_then(|json| json.pointer("/error/message")?.as_str().map(str::to_owned))
        .or_else(|| match run {
            Launch::Failed { error, .. } => Some(error.message.clone()),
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
    let rate_limited = texts.iter().any(|text| mentions_rate_limit(text)) || status == Some(429);
    let meaningful = error_message.is_some() || stderr.as_deref().and_then(stderr_summary).is_some();
    let class = classify_class(Classify {
        outcome,
        stop_reason,
        error_code,
        rate_limited,
        status,
        terminated_evidence: texts.iter().any(|text| text.to_ascii_lowercase().contains("herder stop")),
        meaningful,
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

/// Only a rate limit or a provider error carrying a retryable HTTP status (429 or 5xx) is
/// retryable; terminated, usage, timeout and launch failures never are.
fn retryable(class: FailureClass, status: Option<u16>) -> bool {
    matches!(class, FailureClass::RateLimited)
        || (matches!(class, FailureClass::ProviderError) && matches!(status, Some(429 | 500 | 502 | 503 | 504)))
}

struct Classify<'a> {
    outcome: Option<&'a str>,
    stop_reason: Option<&'a str>,
    error_code: Option<&'a str>,
    rate_limited: bool,
    status: Option<u16>,
    /// Evidence that the worker was stopped by herder rather than by the provider.
    terminated_evidence: bool,
    /// Any producer-side error evidence beyond Vibe's unconditional Keychain boilerplate.
    meaningful: bool,
    launch_failed: bool,
}

fn classify_class(signals: Classify) -> FailureClass {
    if signals.rate_limited {
        return FailureClass::RateLimited;
    }
    match signals.outcome {
        Some("terminated") => return FailureClass::Terminated,
        Some("deadline" | "time_limit") => return FailureClass::Timeout,
        Some("usage_error" | "config_error") => return FailureClass::UsageError,
        _ => {}
    }
    if signals.stop_reason == Some("interrupted") || signals.terminated_evidence {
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
    // A launched worker that failed with no export outcome and no error evidence died without
    // reporting; anything less clear-cut (an unrecognized outcome) stays `unknown`.
    if signals.outcome.is_none() && !signals.meaningful {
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
        .find(|line| !line.contains(KEYCHAIN_BOILERPLATE) && !line.to_ascii_lowercase().contains(RETRY_AFTER_LEAD))
        .map(|line| single_line(line, SUMMARY_LIMIT))
        .filter(|line| !line.is_empty())
}

/// Extract an explicit HTTP status code from a strict phrase; a bare three-digit number or a longer
/// status number (`HTTP status 4290`) never matches.
pub fn http_status(text: &str) -> Option<u16> {
    let lowered = text.to_ascii_lowercase();
    for prefix in ["http status ", "status code ", "http "] {
        for (at, _) in lowered.match_indices(prefix) {
            let rest = &lowered[at + prefix.len()..];
            let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
            if digits.len() != 3 {
                continue;
            }
            let boundary = rest.chars().nth(3).is_none_or(|next| !next.is_ascii_digit());
            if !boundary {
                continue;
            }
            if let Ok(status) = digits.parse::<u16>()
                && (100..=599).contains(&status)
            {
                return Some(status);
            }
        }
    }
    None
}

fn mentions_rate_limit(text: &str) -> bool {
    let lowered = text.to_ascii_lowercase();
    if RATE_LIMIT_PHRASES.iter().any(|phrase| lowered.contains(phrase)) {
        return true;
    }
    if http_status(text) == Some(429) {
        return true;
    }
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
    fn http_status_matches_only_strict_phrases_at_boundaries() {
        assert_eq!(http_status("failed with HTTP status 500: litellm"), Some(500));
        assert_eq!(http_status("provider returned HTTP 429"), Some(429));
        assert_eq!(http_status("upstream status code 503 then retry"), Some(503));
        assert_eq!(http_status("HTTP status 4290"), None);
        assert_eq!(http_status("status code 4291"), None);
        assert_eq!(http_status("worker exited after 4290ms on pid 429"), None);
        assert_eq!(http_status("http 101"), Some(101));
    }

    #[test]
    fn classification_marks_only_rate_limited_and_five_xx_provider_errors_retryable() {
        let class = |outcome, stop_reason, error_code, status, rate_limited, launch_failed| {
            classify_class(Classify {
                outcome,
                stop_reason,
                error_code,
                rate_limited,
                status,
                terminated_evidence: false,
                meaningful: false,
                launch_failed,
            })
        };
        assert_eq!(class(Some("error"), None, None, Some(429), true, false), FailureClass::RateLimited);
        assert_eq!(
            class(Some("infrastructure_failure"), None, None, Some(500), false, false),
            FailureClass::ProviderError
        );
        assert_eq!(
            class(Some("infrastructure_failure"), None, Some("backend_error"), None, false, false),
            FailureClass::ProviderError
        );
        assert_eq!(class(Some("terminated"), Some("interrupted"), None, None, false, false), FailureClass::Terminated);
        assert_eq!(class(None, Some("interrupted"), None, None, false, false), FailureClass::Terminated);
        assert_eq!(class(Some("usage_error"), None, None, None, false, false), FailureClass::UsageError);
        assert_eq!(class(Some("deadline"), None, None, None, false, false), FailureClass::Timeout);
        assert_eq!(class(None, None, None, None, false, true), FailureClass::LaunchFailed);
        assert_eq!(class(None, None, None, None, false, false), FailureClass::ProcessDied);
        assert_eq!(class(Some("weird_future_outcome"), None, None, None, false, false), FailureClass::Unknown);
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
        for status in [429, 500, 502, 503, 504] {
            assert!(retryable(FailureClass::ProviderError, Some(status)), "{status} should be retryable");
        }
        for status in [None, Some(400), Some(401), Some(404), Some(501)] {
            assert!(!retryable(FailureClass::ProviderError, status), "{status:?} must not be retryable");
        }
    }

    #[test]
    fn stderr_summary_skips_keychain_boilerplate() {
        let stderr = "Reading API keys from the macOS Keychain (set them as environment variables to skip this)\nfatal: provider rejected request\n";
        assert_eq!(stderr_summary(stderr).as_deref(), Some("fatal: provider rejected request"));
        let only_boilerplate = "Reading API keys from the macOS Keychain\n";
        assert_eq!(stderr_summary(only_boilerplate), None);
    }
}
