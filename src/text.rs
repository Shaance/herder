//! Single-line, terminal-safe text helpers shared by failure summaries and live tail events.

/// Strip ANSI escapes and control characters, collapse whitespace, and cap at `limit` chars.
pub fn single_line(raw: &str, limit: usize) -> String {
    let stripped = strip_ansi(raw);
    let mut collapsed = String::with_capacity(stripped.len().min(limit * 4));
    let mut pending_space = false;
    for ch in stripped.chars() {
        if ch.is_whitespace() || ch.is_control() {
            pending_space = !collapsed.is_empty();
            continue;
        }
        if pending_space {
            collapsed.push(' ');
            pending_space = false;
        }
        collapsed.push(ch);
    }
    cap(&collapsed, limit)
}

/// Cap a single-line string at `limit` characters, appending an ellipsis when cut.
pub fn cap(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    if limit == 0 {
        return String::new();
    }
    let mut cut: String = text.chars().take(limit.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Bounded multi-line detail: ANSI and control characters (except newline and tab) removed, then truncated.
pub fn bounded_detail(raw: &str, limit: usize) -> String {
    let stripped = strip_ansi(raw);
    let mut cleaned = String::with_capacity(stripped.len().min(limit * 2));
    for ch in stripped.chars() {
        match ch {
            '\n' | '\t' => cleaned.push(ch),
            '\r' => cleaned.push('\n'),
            ch if ch.is_control() => {}
            ch => cleaned.push(ch),
        }
    }
    let cleaned = cleaned.trim();
    if cleaned.chars().count() <= limit {
        return cleaned.to_owned();
    }
    let mut cut: String = cleaned.chars().take(limit.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// Drop CSI (`ESC [ ... final`), OSC (`ESC ] ... BEL/ST`) and other two-byte terminal escapes.
pub fn strip_ansi(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\u{1b}' {
            out.push(ch);
            continue;
        }
        match chars.peek().copied() {
            Some('[') => {
                chars.next();
                for next in chars.by_ref() {
                    if ('\u{40}'..='\u{7e}').contains(&next) {
                        break;
                    }
                }
            }
            Some(']') => {
                chars.next();
                while let Some(next) = chars.next() {
                    if next == '\u{7}' {
                        break;
                    }
                    if next == '\u{1b}' && chars.peek() == Some(&'\\') {
                        chars.next();
                        break;
                    }
                }
            }
            Some(next) => {
                chars.next();
                // A charset designation (`ESC ( B`) carries one extra byte.
                if matches!(next, '(' | ')' | '#') {
                    chars.next();
                }
            }
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_line_strips_ansi_controls_collapses_whitespace_and_caps() {
        let raw = "\u{1b}[31mRate limit\u{1b}[0m exceeded\r\n\tfor  \u{7}alpha   model  ";
        assert_eq!(single_line(raw, 200), "Rate limit exceeded for alpha model");
        let long = "x".repeat(240);
        let capped = single_line(&long, 200);
        assert_eq!(capped.chars().count(), 200);
        assert!(capped.ends_with('…'));
    }

    #[test]
    fn bounded_detail_keeps_newlines_and_strips_other_controls() {
        let raw = "line one\u{1b}[0m\nline two\u{7}\tend";
        assert_eq!(bounded_detail(raw, 100), "line one\nline two\tend");
        assert_eq!(bounded_detail(&"y".repeat(30), 10).chars().count(), 10);
    }

    #[test]
    fn strip_ansi_handles_csi_osc_and_charset_escapes() {
        assert_eq!(strip_ansi("\u{1b}]0;title\u{7}ok"), "ok");
        assert_eq!(strip_ansi("\u{1b}]8;;https://x\u{1b}\\link"), "link");
        assert_eq!(strip_ansi("\u{1b}(Btext"), "text");
        assert_eq!(strip_ansi("plain"), "plain");
    }
}
