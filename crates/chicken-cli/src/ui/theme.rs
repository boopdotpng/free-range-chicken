//! Warm, restrained sunlit palette. Truecolor, tuned for dark backgrounds while leaving
//! the terminal's own background untouched.
use ratatui::style::Color;

/// Yolk highlight: live dot, active verb, primary cursor accents.
pub const ACCENT: Color = Color::Rgb(242, 198, 109);
/// Straw: file mutations, settled edit pips, warm secondary highlights.
pub const STRAW: Color = Color::Rgb(213, 175, 105);
/// Feather gray: secondary text, settled targets, chrome labels.
pub const MUTED: Color = Color::Rgb(165, 160, 153);
/// Warm stone: elapsed timers, verbs, quiet read/search pips.
pub const DIM: Color = Color::Rgb(118, 113, 106);
/// Meadow green: passing commands, diff additions, healthy completions.
pub const GREEN: Color = Color::Rgb(155, 175, 130);
/// Warm charcoal: composer rules, storyline rails, subtle dividers.
pub const RULE: Color = Color::Rgb(78, 74, 68);
/// Between body rows of a table whose rows wrap: dimmer than `RULE`.
pub const ROW_RULE: Color = Color::Rgb(58, 55, 50);
/// Morning sky: chips, subagent chicks, and secondary accents.
pub const CHIP: Color = Color::Rgb(140, 175, 192);
pub const CHIP_SELECTED: Color = Color::Rgb(48, 60, 68);
/// Cool morning mist: inline code & unhighlighted code blocks against warm eggshell prose.
pub const CODE: Color = Color::Rgb(168, 192, 206);
pub const LINK: Color = Color::Rgb(140, 175, 192);
/// Warm dark paper behind user messages and steers.
pub const PAPER: Color = Color::Rgb(46, 44, 40);
/// Eggshell: primary text.
pub const INK: Color = Color::Rgb(232, 227, 217);
/// Soft feather-eggshell for settled stretch headers.
pub const SETTLED: Color = Color::Rgb(196, 191, 182);
/// Comb red: failures, diff deletions, error streaks.
pub const FAILED: Color = Color::Rgb(214, 107, 85);

/// Breathing yolk accent for live activity dots; static under reduced motion.
pub fn pulse(epoch: std::time::Instant, now: std::time::Instant, reduced: bool) -> Color {
    if reduced {
        return ACCENT;
    }
    let phase = (now.duration_since(epoch).as_millis() % 1400) as f64 / 1400.;
    let k = 0.5 - 0.5 * (phase * std::f64::consts::TAU).cos();
    let mix = |lo: f64, hi: u8| (lo + (hi as f64 - lo) * k) as u8;
    Color::Rgb(mix(108., 242), mix(88., 198), mix(54., 109))
}
