//! Small text helpers shared by the view model and its frontends.
use std::path::Path;

/// Drop control characters (keeping newlines) so model or tool text can't move the cursor.
pub fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

/// The first non-blank line, trimmed and cut to `max` characters.
pub fn one_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() <= max {
        line.to_owned()
    } else {
        format!(
            "{}…",
            line.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
}

pub fn file_name(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    Path::new(trimmed)
        .file_name()
        .map_or_else(|| trimmed.to_owned(), |n| n.to_string_lossy().into_owned())
}

/// `8s`, `1m 04s`, `1h 02m`: whole units, no decimals. Most tool calls take well under a
/// second, so human-facing text mostly uses [`took`], which shows nothing for those.
pub fn duration(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..60 => format!("{s}s"),
        60..3600 => format!("{}m {:02}s", s / 60, s % 60),
        _ => format!("{}h {:02}m", s / 3600, s % 3600 / 60),
    }
}

/// How long something took, or `None` under a second (instant is the default; never `0s`).
pub fn took(ms: u64) -> Option<String> {
    (ms >= 1000).then(|| duration(ms))
}

/// `" · 8s"` after a label, or nothing when instant.
pub fn took_suffix(ms: u64) -> String {
    took(ms).map(|t| format!(" · {t}")).unwrap_or_default()
}

/// A process outcome for people: only failures say anything (`exit 2`, `killed`).
pub fn exit_status(code: Option<i32>) -> Option<String> {
    match code {
        Some(0) => None,
        Some(c) => Some(format!("exit {c}")),
        None => Some("killed".into()),
    }
}

/// `950`, `1.9k`, `12k`.
pub fn tokens(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..10_000 if n % 1000 != 0 => format!("{:.1}k", n as f64 / 1000.),
        _ => format!("{}k", n / 1000),
    }
}

/// `340 B`, `1.2 KB`, `14 KB`: human-readable byte size for streamed arguments.
pub fn bytes_short(n: usize) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 10 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.)
    } else {
        format!("{} KB", n / 1024)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert_eq!(duration(4200), "4s");
        assert_eq!(duration(12_000), "12s");
        assert_eq!(duration(64_000), "1m 04s");
        assert_eq!(duration(185_000), "3m 05s");
        assert_eq!(duration(3_720_000), "1h 02m");
        assert_eq!(took(0), None);
        assert_eq!(took(999), None);
        assert_eq!(took(1000).as_deref(), Some("1s"));
        assert_eq!(took(8700).as_deref(), Some("8s"));
        assert_eq!(took_suffix(300), "");
        assert_eq!(took_suffix(6100), " · 6s");
        assert_eq!(exit_status(Some(0)), None);
        assert_eq!(exit_status(Some(2)).as_deref(), Some("exit 2"));
        assert_eq!(exit_status(None).as_deref(), Some("killed"));
        assert_eq!(tokens(950), "950");
        assert_eq!(tokens(1900), "1.9k");
        assert_eq!(tokens(12_345), "12k");
        assert_eq!(bytes_short(340), "340 B");
        assert_eq!(bytes_short(1536), "1.5 KB");
        assert_eq!(bytes_short(14_000), "13 KB");
        assert_eq!(one_line("\n  first line  \nsecond", 5), "firs…");
        assert_eq!(clean("a\x1b[2Jb\nc"), "a[2Jb\nc");
        assert_eq!(file_name("/x/src/lib.rs/"), "lib.rs");
    }
}
