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

// Keep each dark/light pair next to its semantic name and generate the matching accessors.
macro_rules! palette {
    ($($(#[$doc:meta])* $name:ident: $dark:tt, $light:tt;)*) => {
        #[derive(Clone, Copy, Debug)]
        pub struct Palette {
            $($(#[$doc])* pub $name: Color,)*
        }
        pub const DARK: Palette = Palette { $($name: Color::Rgb $dark,)* };
        pub const LIGHT: Palette = Palette { $($name: Color::Rgb $light,)* };
        $(palette!(@getter $name);)*
    };
    // The pulse uses both endpoints from one palette snapshot.
    (@getter chick_lo) => {};
    (@getter chick_hi) => {};
    (@getter $name:ident) => {
        #[inline]
        pub fn $name() -> Color { palette().$name }
    };
}

palette! {
    /// Yolk highlight: live dot, active verb, primary cursor accents.
    accent: (242, 198, 109), (186, 110, 12);
    /// Straw: file mutations, settled edit pips, warm secondary highlights.
    straw: (213, 175, 105), (162, 102, 18);
    /// Feather gray: secondary text, settled targets, chrome labels.
    muted: (165, 160, 153), (104, 98, 90);
    /// Warm stone: elapsed timers, verbs, quiet read/search pips.
    dim: (118, 113, 106), (138, 132, 124);
    /// Meadow green: passing commands, diff additions, healthy completions.
    green: (155, 175, 130), (54, 120, 58);
    /// Warm charcoal / sandstone: composer rules, storyline rails, subtle dividers.
    rule: (78, 74, 68), (204, 198, 189);
    /// Between body rows of a table whose rows wrap: dimmer than `rule`.
    row_rule: (58, 55, 50), (224, 219, 212);
    /// Morning sky: chips, subagent chicks, and secondary accents.
    chip: (140, 175, 192), (32, 104, 138);
    chip_selected: (48, 60, 68), (210, 228, 238);
    /// Cool morning mist / slate: inline code & unhighlighted code blocks.
    code: (168, 192, 206), (40, 92, 128);
    link: (140, 175, 192), (30, 98, 148);
    /// Subtle surface tint behind user messages and steers.
    paper: (46, 44, 40), (236, 232, 224);
    /// Warm highlight for mouse-dragged text selection.
    select_bg: (68, 58, 42), (245, 224, 178);
    /// Primary text.
    ink: (232, 227, 217), (34, 31, 27);
    /// Soft primary text for settled stretch headers.
    settled: (196, 191, 182), (72, 67, 60);
    /// Comb red: failures, diff deletions, error streaks.
    failed: (214, 107, 85), (192, 56, 42);
    /// Shell mode (`!`) composer border, prompt sigil, and badge.
    shell: (236, 108, 168), (194, 42, 114);
    /// Low and high ends of the live title's light sweep.
    honey: (237, 166, 87), (176, 94, 14);
    sunlight: (255, 248, 204), (238, 166, 32);
    /// Low and high ends of a running background chick's heartbeat.
    chick_lo: (84, 114, 130), (30, 88, 118);
    chick_hi: (176, 212, 228), (72, 148, 186);
}

#[inline]
pub fn palette() -> &'static Palette {
    if is_light() { &LIGHT } else { &DARK }
}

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
    let phase = (now.saturating_duration_since(epoch).as_millis() % 1600) as f64 / 1600.;
    let k = 0.5 - 0.5 * (phase * std::f64::consts::TAU).cos();
    blend(p.chick_lo, p.chick_hi, k)
}
