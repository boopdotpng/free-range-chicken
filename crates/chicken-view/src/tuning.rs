//! Display thresholds and glyphs shared across frontends.
use std::time::Duration;

/// Bytes within this long count as streaming: the sun pulses and live edit shimmer runs.
pub const STREAMING_WINDOW: Duration = Duration::from_millis(400);
/// Silence before showing a dim `waiting on <model> · Ns` notice.
/// Set above routine high-effort hidden reasoning bursts so normal thinking isn't mislabeled.
pub const STALL_AFTER: Duration = Duration::from_secs(25);
/// Foreground command runtime before showing a dim elapsed seconds suffix.
pub const COMMAND_ELAPSED_AFTER: Duration = Duration::from_secs(5);
/// Minimum open duration for a reasoning item before showing a reasoning indicator
/// (keeps Astra silent while still surfacing real reasoning models switched via `/model`).
pub const REASONING_AFTER: Duration = Duration::from_secs(2);
/// Minimum dwell time for rapid nested `code` operations in the live frontier.
pub const NOW_HOLD: Duration = Duration::from_millis(600);
/// Consecutive failed steps before the stretch is flagged as in trouble.
pub const TROUBLE_STREAK: usize = 3;

pub const FAILED_GLYPH: char = '✗';
/// A one-cell sun grows rays, lingering at the extremes of the cycle.
pub const SPINNER: [char; 10] = ['✦', '✶', '✷', '✸', '✹', '✹', '✸', '✷', '✶', '✦'];
/// How long each spinner frame shows.
pub const SPINNER_FRAME: Duration = Duration::from_millis(140);

/// The spinner frame `elapsed` into an animation.
pub fn spinner(elapsed: Duration) -> char {
    let frame = elapsed.as_millis() / SPINNER_FRAME.as_millis().max(1);
    SPINNER[frame as usize % SPINNER.len()]
}

/// Background jobs and waits. Plain ASCII: `◷` and friends render wider than one cell in
/// many fonts.
pub const JOB_GLYPH: char = '~';

/// Newly committed prose warms up to full ink over this long.
pub const INK_FADE: Duration = Duration::from_millis(120);

/// Columns left blank before the startup pixel chicken banner so it never touches the left edge.
pub const BANNER_MARGIN: u16 = 2;

/// Cozy presentation names for subagents (`agent-1` → `Pip`, `agent-2` → `Miso`, …).
/// Wire identifiers stay `agent-1` so the model never spends tokens on nicknames.
const CHICK_NAMES: [&str; 12] = [
    "Pip", "Miso", "Biscuit", "Sesame", "Mochi", "Bean",
    "Poppy", "Pebble", "Clover", "Nugget", "Crumb", "Pepper",
];

pub fn chick_name(wire_name: &str) -> String {
    if let Some(n) = wire_name
        .strip_prefix("agent-")
        .and_then(|s| s.parse::<usize>().ok())
        .filter(|&n| n >= 1)
    {
        let idx = (n - 1) % CHICK_NAMES.len();
        let cycle = (n - 1) / CHICK_NAMES.len();
        if cycle == 0 {
            CHICK_NAMES[idx].to_owned()
        } else {
            format!("{} {}", CHICK_NAMES[idx], cycle + 1)
        }
    } else {
        wire_name.to_owned()
    }
}

/// Leads each queued message above the composer.
pub const QUEUE_GLYPH: char = '↳';
/// Queued messages listed before `+N more`.
pub const QUEUE_ROWS: usize = 4;
/// Between the effort the last request used and the one the next will use.
pub const EFFORT_PENDING: &str = " → ";
/// Fast mode switched on but not yet carried by a request.
pub const FAST_PENDING_ON: &str = "fast…";
/// Fast mode switched off but the last request still used it.
pub const FAST_PENDING_OFF: &str = "fast off…";
/// Columns left blank on each side of the transcript (and the rows under it). Markers (`●`,
/// `❯`, `↳`) sit at this column, wrapped text two to the right.
pub const TRANSCRIPT_MARGIN: u16 = 0;
/// Transcript rows per mouse-wheel event. Trackpads send many small events, so one row each
/// keeps them precise.
pub const WHEEL_ROWS: i32 = 1;
/// Rows of the `/` command menu before it scrolls.
pub const COMMAND_ROWS: usize = 6;
