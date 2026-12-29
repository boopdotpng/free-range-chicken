//! Every knob of the stretch display in one place, to tune against real Astra runs. Glyphs are
//! plain characters, so any frontend can use them.
use crate::activity::StepKind;
use std::time::Duration;

/// A phase label stays at least this long, so sub-second reasoning doesn't flicker.
pub const PHASE_HOLD: Duration = Duration::from_millis(300);
/// Consecutive failed steps before the stretch is flagged as in trouble.
pub const TROUBLE_STREAK: usize = 3;
/// Between the parts of a settled stretch's summary.
pub const SUMMARY_SEPARATOR: &str = " · ";
/// Targets listed per summary line before `+N`.
pub const SUMMARY_TARGETS: usize = 4;

pub const FAILED_GLYPH: char = '✗';
/// Subtle grain-pip pulse used on the status line when no stretch is open: uniform single-width
/// dots that breathe calmly without flashing letters.
pub const SPINNER: [char; 6] = ['·', '•', '●', '●', '•', '·'];
/// How long each spinner frame shows.
pub const SPINNER_FRAME: Duration = Duration::from_millis(160);

/// The spinner frame `elapsed` into an animation.
pub fn spinner(elapsed: Duration) -> char {
    let frame = elapsed.as_millis() / SPINNER_FRAME.as_millis().max(1);
    SPINNER[frame as usize % SPINNER.len()]
}

/// Live tip pip for the grain-pip trail (steady hollow ring so only the header dot breathes).
pub const LIVE_PIP: char = '◦';

/// Background jobs and waits. Plain ASCII: `◷` and friends render wider than one cell in
/// many fonts and knock the step strip out of line.
pub const JOB_GLYPH: char = '~';

/// What each grain-pip stands for, for the Ctrl+O view.
pub const GLYPH_LEGEND: &[(char, &str)] = &[
    ('·', "read/search"),
    ('•', "run/edit"),
    ('◆', "chick/message"),
    (FAILED_GLYPH, "failed"),
];

/// After a run that went to the background, in the `ran` line.
pub const BACKGROUND_NOTE: &str = "(background)";

/// Grain pip for a completed step: quiet dots for exploration, fuller pips for runs and edits
/// (color carries the rest), diamonds for subagents and messages.
pub fn glyph(kind: StepKind) -> char {
    match kind {
        StepKind::Read | StepKind::Search => '·',
        StepKind::Run | StepKind::Edit | StepKind::Mcp | StepKind::Wait | StepKind::Other => '•',
        StepKind::Agent | StepKind::Message => '◆',
    }
}

/// Recent chronological beats shown in a live vertical storyline before older ones roll up.
pub const STORYLINE_BEATS: usize = 4;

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

/// What the now-line says while the model writes a call of this kind.
pub fn writing(kind: StepKind) -> &'static str {
    match kind {
        StepKind::Read => "writing a read",
        StepKind::Search => "writing a search",
        StepKind::Run => "writing a command",
        StepKind::Edit => "writing an edit",
        StepKind::Agent => "writing a task",
        StepKind::Message => "writing a message",
        StepKind::Mcp => "writing an MCP call",
        StepKind::Wait | StepKind::Other => "writing a call",
    }
}

/// Present participle for live lines, e.g. a subagent's current step.
pub fn doing(kind: StepKind) -> &'static str {
    match kind {
        StepKind::Read => "reading",
        StepKind::Search => "searching",
        StepKind::Run => "running",
        StepKind::Edit => "editing",
        StepKind::Agent => "delegating",
        StepKind::Message => "messaging",
        StepKind::Mcp => "calling",
        StepKind::Wait => "waiting",
        StepKind::Other => "working",
    }
}

/// Leads each queued message above the composer.
pub const QUEUE_GLYPH: char = '↳';
/// Marks a queued message that waits for its own turn rather than joining this one.
pub const QUEUE_NEXT_TURN: &str = "next turn · ";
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
/// On the composer rule while a background context compaction runs.
pub const COMPACTING: &str = "compacting…";
