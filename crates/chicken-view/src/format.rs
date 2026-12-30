//! Small text helpers shared by the view model and its frontends.
pub use chicken_core::types::one_line;
use std::path::Path;

/// Drop control characters (keeping newlines) so model or tool text can't move the cursor.
pub fn clean(text: &str) -> String {
    text.chars()
        .filter(|c| *c == '\n' || !c.is_control())
        .collect()
}

pub fn file_name(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches('/');
    Path::new(trimmed)
        .file_name()
        .map_or_else(|| trimmed.to_owned(), |n| n.to_string_lossy().into_owned())
}

/// `8s`, `1m 04s`, `30m`, `1h 02m`: whole units, no decimals. Most tool calls take well under a
/// second, so human-facing text mostly uses [`took`], which shows nothing for those.
pub fn duration(ms: u64) -> String {
    chicken_core::types::format_duration_secs(ms / 1000)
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

/// `950`, `1.9k`, `12k`, `1M`, `1.6M`, `10M`.
pub fn tokens(n: u64) -> String {
    fn scaled(n: u64, unit: u64, suffix: char) -> String {
        if n < unit * 10 - unit / 20 {
            let tenths = (n + unit / 20) / (unit / 10);
            if tenths % 10 == 0 {
                format!("{}{suffix}", tenths / 10)
            } else {
                format!("{}.{}{suffix}", tenths / 10, tenths % 10)
            }
        } else {
            format!("{}{suffix}", (n + unit / 2) / unit)
        }
    }
    if n < 1_000 {
        n.to_string()
    } else if n < 999_500 {
        scaled(n, 1_000, 'k')
    } else {
        scaled(n, 1_000_000, 'M')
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
        assert_eq!(duration(105_000), "1m 45s");
        assert_eq!(duration(185_000), "3m 05s");
        assert_eq!(duration(1_800_000), "30m");
        assert_eq!(duration(3_600_000), "1h");
        assert_eq!(duration(3_720_000), "1h 02m");
        assert_eq!(duration(5_400_000), "1h 30m");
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
        assert_eq!(tokens(1000), "1k");
        assert_eq!(tokens(1001), "1k");
        assert_eq!(tokens(1900), "1.9k");
        assert_eq!(tokens(9950), "10k");
        assert_eq!(tokens(12_345), "12k");
        assert_eq!(tokens(999_500), "1M");
        assert_eq!(tokens(1_000_000), "1M");
        assert_eq!(tokens(1_555_000), "1.6M");
        assert_eq!(tokens(9_653_000), "9.7M");
        assert_eq!(tokens(10_000_000), "10M");
        assert_eq!(one_line("\n  first line  \nsecond", 5), "firs…");
        assert_eq!(clean("a\x1b[2Jb\nc"), "a[2Jb\nc");
        assert_eq!(file_name("/x/src/lib.rs/"), "lib.rs");
    }
}
