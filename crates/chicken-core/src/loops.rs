//! Recurring thread wakeups (`loop` tool & `/loop <interval> <prompt>`).
//!
//! Plugs directly into `Engine::next_wakeup()` so an idle thread wakes on schedule without
//! polling or burning tokens while waiting.

use anyhow::{Result, bail};
use chrono::Utc;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

/// Maximum interval accepted by `parse_interval` (7 days).
const MAX_INTERVAL_SECS: u64 = 7 * 86_400;

/// Parse a human interval such as `30s`, `5m`, `1h`, `1h20m`, `1h 20m`, `2d`, `90m`.
pub fn parse_interval(raw: &str) -> Result<Duration> {
    let s = raw.trim();
    if s.is_empty() {
        bail!("interval is empty (try e.g. 5m, 1h, 1h20m, 30s)");
    }
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut total_secs: u64 = 0;
    let mut parsed_any = false;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let num_start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        if i == num_start {
            bail!("invalid interval {raw:?} (expected e.g. 5m, 1h, 1h20m, 30s)");
        }
        let value: u64 = s[num_start..i]
            .parse()
            .map_err(|_| anyhow::anyhow!("interval number too large in {raw:?}"))?;
        let unit_start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let unit = s[unit_start..i].to_ascii_lowercase();
        let mult: u64 = match unit.as_str() {
            "s" | "sec" | "secs" | "second" | "seconds" => 1,
            "m" | "min" | "mins" | "minute" | "minutes" => 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600,
            "d" | "day" | "days" => 86_400,
            "" => bail!("missing unit in interval {raw:?} (add s, m, h, or d — e.g. 5m, 1h20m)"),
            other => bail!("unknown interval unit {other:?} in {raw:?} (use s, m, h, or d)"),
        };
        let add = value
            .checked_mul(mult)
            .ok_or_else(|| anyhow::anyhow!("interval overflow in {raw:?}"))?;
        total_secs = total_secs
            .checked_add(add)
            .ok_or_else(|| anyhow::anyhow!("interval overflow in {raw:?}"))?;
        parsed_any = true;
    }
    if !parsed_any || total_secs == 0 {
        bail!("interval must be at least 1s (got {raw:?})");
    }
    if total_secs > MAX_INTERVAL_SECS {
        bail!("interval cannot exceed 7d (got {raw:?})");
    }
    Ok(Duration::from_secs(total_secs))
}

/// Format an interval in compact human form (`30s`, `5m`, `1h`, `1h 20m`, `2d`).
pub fn format_interval(secs: u64) -> String {
    if secs == 0 {
        return "0s".to_owned();
    }
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let hours = rem / 3_600;
    let rem = rem % 3_600;
    let mins = rem / 60;
    let s = rem % 60;
    let mut parts = Vec::new();
    if days > 0 {
        parts.push(format!("{days}d"));
    }
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if mins > 0 {
        parts.push(format!("{mins}m"));
    }
    if s > 0 {
        parts.push(format!("{s}s"));
    }
    parts.join(" ")
}

/// Format a live countdown to the next firing (`4m 12s`, `1h 19m`, `18s`, `now`).
pub fn format_countdown(secs: u64) -> String {
    if secs == 0 {
        return "now".to_owned();
    }
    if secs < 60 {
        return format!("{secs}s");
    }
    if secs < 3_600 {
        let m = secs / 60;
        let s = secs % 60;
        return if s == 0 {
            format!("{m}m")
        } else {
            format!("{m}m {s:02}s")
        };
    }
    let h = secs / 3_600;
    let m = (secs % 3_600) / 60;
    if m == 0 {
        format!("{h}h")
    } else {
        format!("{h}h {m:02}m")
    }
}

/// Serializable status of one active loop (for UI status bar, events, and model `loop("list")`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LoopSnapshot {
    pub id: String,
    pub interval_secs: u64,
    pub prompt: String,
    pub fired: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remaining: Option<u64>,
    /// Unix epoch milliseconds when this loop next fires.
    pub next_fire_ms: i64,
}

impl LoopSnapshot {
    /// Seconds left until the next firing, clamped at 0.
    pub fn secs_until_next(&self) -> u64 {
        let now_ms = Utc::now().timestamp_millis();
        ((self.next_fire_ms - now_ms).max(0) as u64) / 1000
    }
}

/// One fired loop wakeup delivered to the model.
#[derive(Debug, Clone)]
pub struct LoopFired {
    pub id: String,
    pub interval_secs: u64,
    pub prompt: String,
    pub run_number: u64,
    pub remaining: Option<u64>,
}

impl LoopFired {
    /// Factual notice text injected as the wakeup turn input.
    pub fn render(&self) -> String {
        let every = format_interval(self.interval_secs);
        let tail = match self.remaining {
            Some(0) => ", final run".to_owned(),
            Some(n) => format!(", {n} left"),
            None => String::new(),
        };
        format!(
            "[Loop {} (every {every}, run #{}{tail})]\n{}",
            self.id, self.run_number, self.prompt
        )
    }
}

struct LiveLoop {
    id: String,
    interval: Duration,
    prompt: String,
    fired: u64,
    remaining: Option<u64>,
    next_fire: Instant,
    next_fire_ms: i64,
}

impl LiveLoop {
    fn snapshot(&self) -> LoopSnapshot {
        LoopSnapshot {
            id: self.id.clone(),
            interval_secs: self.interval.as_secs().max(1),
            prompt: self.prompt.clone(),
            fired: self.fired,
            remaining: self.remaining,
            next_fire_ms: self.next_fire_ms,
        }
    }
}

/// Thread-safe registry of active recurring loops on an engine.
pub struct LoopTable {
    entries: std::sync::Mutex<Vec<LiveLoop>>,
    seq: AtomicU64,
    notify: Arc<Notify>,
}

impl Default for LoopTable {
    fn default() -> Self {
        Self {
            entries: std::sync::Mutex::new(Vec::new()),
            seq: AtomicU64::new(1),
            notify: Arc::new(Notify::new()),
        }
    }
}

impl LoopTable {
    /// Schedule a new recurring loop that fires after `interval` and repeats every `interval`.
    pub fn add(
        &self,
        interval: Duration,
        prompt: String,
        max_runs: Option<u64>,
    ) -> LoopSnapshot {
        let id = format!("loop_{}", self.seq.fetch_add(1, Ordering::SeqCst));
        let next_fire = Instant::now() + interval;
        let next_fire_ms = Utc::now().timestamp_millis() + interval.as_millis() as i64;
        let entry = LiveLoop {
            id,
            interval,
            prompt,
            fired: 0,
            remaining: max_runs.filter(|&n| n > 0),
            next_fire,
            next_fire_ms,
        };
        let snap = entry.snapshot();
        self.entries.lock().unwrap().push(entry);
        self.notify.notify_waiters();
        snap
    }

    /// Cancel one loop by ID, or all loops when `id` is `None` or `Some("all")`.
    /// Returns the IDs that were removed.
    pub fn cancel(&self, id: Option<&str>) -> Vec<String> {
        let mut entries = self.entries.lock().unwrap();
        let all = matches!(id, None | Some("") | Some("all") | Some("*"));
        let mut removed = Vec::new();
        entries.retain(|e| {
            if all || id == Some(e.id.as_str()) {
                removed.push(e.id.clone());
                false
            } else {
                true
            }
        });
        drop(entries);
        if !removed.is_empty() {
            self.notify.notify_waiters();
        }
        removed
    }

    /// Snapshot of all active loops, ordered by soonest next firing.
    pub fn list(&self) -> Vec<LoopSnapshot> {
        let mut snaps: Vec<LoopSnapshot> = self
            .entries
            .lock()
            .unwrap()
            .iter()
            .map(LiveLoop::snapshot)
            .collect();
        snaps.sort_by_key(|s| s.next_fire_ms);
        snaps
    }

    /// Collect all loops due right now and advance (or expire) them.
    pub fn take_due(&self) -> Vec<LoopFired> {
        let now = Instant::now();
        let now_ms = Utc::now().timestamp_millis();
        let mut entries = self.entries.lock().unwrap();
        let mut fired = Vec::new();
        entries.retain_mut(|e| {
            if e.next_fire > now {
                return true;
            }
            e.fired += 1;
            if let Some(rem) = &mut e.remaining {
                *rem = rem.saturating_sub(1);
            }
            let keep = e.remaining != Some(0);
            fired.push(LoopFired {
                id: e.id.clone(),
                interval_secs: e.interval.as_secs().max(1),
                prompt: e.prompt.clone(),
                run_number: e.fired,
                remaining: e.remaining,
            });
            if keep {
                e.next_fire = now + e.interval;
                e.next_fire_ms = now_ms + e.interval.as_millis() as i64;
            }
            keep
        });
        fired
    }

    fn next_deadline(&self) -> Option<Instant> {
        self.entries
            .lock()
            .unwrap()
            .iter()
            .map(|e| e.next_fire)
            .min()
    }

    /// Cancel-safe wait until at least one loop becomes due.
    pub async fn wait_next_due(&self) -> Vec<LoopFired> {
        loop {
            let due = self.take_due();
            if !due.is_empty() {
                return due;
            }
            // Register waiter before inspecting deadlines so concurrent `add()`/`cancel()` can't race.
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match self.next_deadline() {
                Some(at) => {
                    tokio::select! {
                        _ = tokio::time::sleep_until(at.into()) => {}
                        _ = &mut notified => {}
                    }
                }
                None => notified.await,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_formats_intervals() {
        assert_eq!(parse_interval("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_interval("5m").unwrap(), Duration::from_secs(300));
        assert_eq!(parse_interval("1h").unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_interval("1h20m").unwrap(), Duration::from_secs(4800));
        assert_eq!(parse_interval("1h 20m 5s").unwrap(), Duration::from_secs(4805));
        assert_eq!(parse_interval("2d").unwrap(), Duration::from_secs(172_800));
        assert!(parse_interval("").is_err());
        assert!(parse_interval("0s").is_err());
        assert!(parse_interval("5").is_err());
        assert!(parse_interval("10d").is_err());

        assert_eq!(format_interval(4800), "1h 20m");
        assert_eq!(format_interval(300), "5m");
        assert_eq!(format_countdown(252), "4m 12s");
        assert_eq!(format_countdown(45), "45s");
    }

    #[tokio::test]
    async fn loop_table_fires_and_respects_max_runs() {
        let table = LoopTable::default();
        let snap = table.add(Duration::from_millis(30), "check loss".into(), Some(2));
        assert_eq!(snap.id, "loop_1");

        let f1 = table.wait_next_due().await;
        assert_eq!(f1.len(), 1);
        assert_eq!(f1[0].run_number, 1);
        assert_eq!(f1[0].remaining, Some(1));
        assert_eq!(table.list().len(), 1);

        let f2 = table.wait_next_due().await;
        assert_eq!(f2.len(), 1);
        assert_eq!(f2[0].run_number, 2);
        assert_eq!(f2[0].remaining, Some(0));
        assert!(table.list().is_empty(), "loop must expire after max_runs");
    }
}
