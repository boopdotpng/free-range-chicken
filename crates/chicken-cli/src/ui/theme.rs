//! Adaptive warm sunlit palette for both dark and light terminals.
//! Leaves the terminal's own background untouched; switches cleanly between dark and light
//! schemes via startup OSC 11 / DSR 996 detection, live macOS appearance sync, or `/theme`.
use ratatui::style::Color;
use std::sync::atomic::{AtomicBool, Ordering};

static LIGHT_MODE: AtomicBool = AtomicBool::new(false);

pub fn is_light() -> bool {
    LIGHT_MODE.load(Ordering::Relaxed)
}

pub fn set_light(light: bool) -> bool {
    LIGHT_MODE.swap(light, Ordering::Relaxed) != light
}

#[derive(Clone, Copy, Debug)]
pub struct Palette {
    /// Yolk highlight: live dot, active verb, primary cursor accents.
    pub accent: Color,
    /// Straw: file mutations, settled edit pips, warm secondary highlights.
    pub straw: Color,
    /// Feather gray: secondary text, settled targets, chrome labels.
    pub muted: Color,
    /// Warm stone: elapsed timers, verbs, quiet read/search pips.
    pub dim: Color,
    /// Meadow green: passing commands, diff additions, healthy completions.
    pub green: Color,
    /// Warm charcoal / sandstone: composer rules, storyline rails, subtle dividers.
    pub rule: Color,
    /// Between body rows of a table whose rows wrap: dimmer than `rule`.
    pub row_rule: Color,
    /// Morning sky: chips, subagent chicks, and secondary accents.
    pub chip: Color,
    pub chip_selected: Color,
    /// Cool morning mist / slate: inline code & unhighlighted code blocks.
    pub code: Color,
    pub link: Color,
    /// Subtle surface tint behind user messages and steers.
    pub paper: Color,
    /// Warm highlight for mouse-dragged text selection.
    pub select_bg: Color,
    /// Primary text.
    pub ink: Color,
    /// Soft primary text for settled stretch headers.
    pub settled: Color,
    /// Comb red: failures, diff deletions, error streaks.
    pub failed: Color,
    /// Low and high ends of the live title's light sweep.
    pub honey: Color,
    pub sunlight: Color,
    /// Low and high ends of a running background chick's heartbeat.
    pub chick_lo: Color,
    pub chick_hi: Color,
}

pub const DARK: Palette = Palette {
    accent: Color::Rgb(242, 198, 109),
    straw: Color::Rgb(213, 175, 105),
    muted: Color::Rgb(165, 160, 153),
    dim: Color::Rgb(118, 113, 106),
    green: Color::Rgb(155, 175, 130),
    rule: Color::Rgb(78, 74, 68),
    row_rule: Color::Rgb(58, 55, 50),
    chip: Color::Rgb(140, 175, 192),
    chip_selected: Color::Rgb(48, 60, 68),
    code: Color::Rgb(168, 192, 206),
    link: Color::Rgb(140, 175, 192),
    paper: Color::Rgb(46, 44, 40),
    select_bg: Color::Rgb(68, 58, 42),
    ink: Color::Rgb(232, 227, 217),
    settled: Color::Rgb(196, 191, 182),
    failed: Color::Rgb(214, 107, 85),
    honey: Color::Rgb(237, 166, 87),
    sunlight: Color::Rgb(255, 248, 204),
    chick_lo: Color::Rgb(84, 114, 130),
    chick_hi: Color::Rgb(176, 212, 228),
};

pub const LIGHT: Palette = Palette {
    accent: Color::Rgb(186, 110, 12),
    straw: Color::Rgb(162, 102, 18),
    muted: Color::Rgb(104, 98, 90),
    dim: Color::Rgb(138, 132, 124),
    green: Color::Rgb(54, 120, 58),
    rule: Color::Rgb(204, 198, 189),
    row_rule: Color::Rgb(224, 219, 212),
    chip: Color::Rgb(32, 104, 138),
    chip_selected: Color::Rgb(210, 228, 238),
    code: Color::Rgb(40, 92, 128),
    link: Color::Rgb(30, 98, 148),
    paper: Color::Rgb(236, 232, 224),
    select_bg: Color::Rgb(245, 224, 178),
    ink: Color::Rgb(34, 31, 27),
    settled: Color::Rgb(72, 67, 60),
    failed: Color::Rgb(192, 56, 42),
    honey: Color::Rgb(176, 94, 14),
    sunlight: Color::Rgb(238, 166, 32),
    chick_lo: Color::Rgb(30, 88, 118),
    chick_hi: Color::Rgb(72, 148, 186),
};

#[inline]
pub fn palette() -> &'static Palette {
    if is_light() { &LIGHT } else { &DARK }
}

#[inline]
pub fn accent() -> Color { palette().accent }
#[inline]
pub fn straw() -> Color { palette().straw }
#[inline]
pub fn muted() -> Color { palette().muted }
#[inline]
pub fn dim() -> Color { palette().dim }
#[inline]
pub fn green() -> Color { palette().green }
#[inline]
pub fn rule() -> Color { palette().rule }
#[inline]
pub fn row_rule() -> Color { palette().row_rule }
#[inline]
pub fn chip() -> Color { palette().chip }
#[inline]
pub fn chip_selected() -> Color { palette().chip_selected }
#[inline]
pub fn code() -> Color { palette().code }
#[inline]
pub fn link() -> Color { palette().link }
#[inline]
pub fn paper() -> Color { palette().paper }
#[inline]
pub fn select_bg() -> Color { palette().select_bg }
#[inline]
pub fn ink() -> Color { palette().ink }
#[inline]
pub fn settled() -> Color { palette().settled }
#[inline]
pub fn failed() -> Color { palette().failed }
#[inline]
pub fn honey() -> Color { palette().honey }
#[inline]
pub fn sunlight() -> Color { palette().sunlight }

/// Linearly blend two RGB colors (`k` clamped to `0.0..=1.0`).
pub fn blend(a: Color, b: Color, k: f64) -> Color {
    let k = k.clamp(0.0, 1.0);
    match (a, b) {
        (Color::Rgb(r1, g1, b1), Color::Rgb(r2, g2, b2)) => Color::Rgb(
            (r1 as f64 + (r2 as f64 - r1 as f64) * k).round() as u8,
            (g1 as f64 + (g2 as f64 - g1 as f64) * k).round() as u8,
            (b1 as f64 + (b2 as f64 - b1 as f64) * k).round() as u8,
        ),
        _ => a,
    }
}

/// Gentle sky-blue heartbeat for running background chicks; static under reduced motion.
pub fn pulse_chick(epoch: std::time::Instant, now: std::time::Instant, reduced: bool) -> Color {
    let p = palette();
    if reduced {
        return p.chip;
    }
    let phase = (now.duration_since(epoch).as_millis() % 1600) as f64 / 1600.;
    let k = 0.5 - 0.5 * (phase * std::f64::consts::TAU).cos();
    blend(p.chick_lo, p.chick_hi, k)
}
