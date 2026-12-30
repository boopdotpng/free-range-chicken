//! The launch-screen pixel chicken: two vertical pixels per cell using half-blocks,
//! workspace-seeded feather breeds, and handcrafted poses so nothing smears during a peck.
use ratatui::buffer::Buffer;
use ratatui::style::Color;
use std::time::Duration;

// Standing idle bird (11x10 pixels -> 11x5 cells). Dots leave the terminal background untouched.
const IDLE: [&str; 10] = [
    "......r.r..",
    ".....rrrr..",
    ".....wwwww.",
    "w...wwwwkw.",
    ".wwwwwppwoo",
    "wwwwwwwwr..",
    ".wwsswwwr..",
    "..swwwws...",
    "...o..o....",
    "...oo.oo...",
];

// Peck / head-dip pose: tail tips up, head & beak dip cleanly without duplicating the wattle.
const PECK: [&str; 10] = [
    "...........",
    "......r.r..",
    "w....rrrr..",
    ".w..wwwwww.",
    "wwwwwwwwkw.",
    "wwwwwwppwoo",
    ".wwsswwwr..",
    "..swwwws...",
    "...o..o....",
    "...oo.oo...",
];

// Startled / alert pose: comb and head perk up slightly on trouble.
const ALERT: [&str; 10] = [
    ".....rr.r..",
    ".....rrrr..",
    ".....wwwkw.",
    "w...wwwwwoo",
    ".wwwwwppwr.",
    "wwwwwwww...",
    ".wwsswww...",
    "..swwwws...",
    "...o..o....",
    "...oo.oo...",
];

// Nap pose: head tucked in and eyes closed during compaction.
const NAP: [&str; 10] = [
    "...........",
    "......r.r..",
    ".....rrrr..",
    "....wwwwww.",
    "w..wwwwwww.",
    ".wwwwwppwoo",
    "wwwsswwwr..",
    "..swwwws...",
    "...oo.oo...",
    "...........",
];

pub const ROWS: usize = IDLE.len() / 2;
pub const COLS: usize = IDLE[0].len();

/// Intro cue timestamps: idle -> peck -> idle -> blink -> settled idle.
pub const CUES: [Duration; 4] = [
    Duration::from_millis(260),
    Duration::from_millis(410),
    Duration::from_millis(850),
    Duration::from_millis(970),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pose {
    Idle,
    Peck,
    Blink,
    Alert,
    Nap,
}

impl Pose {
    pub fn from_intro_step(step: usize) -> Self {
        match step {
            1 => Self::Peck,
            3 => Self::Blink,
            _ => Self::Idle,
        }
    }
}

/// Deterministic workspace breed: same project directory, same resident chicken every time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Breed {
    body: Color,
    wing: Color,
    cheek: Color,
    comb: Color,
    beak: Color,
    eye: Color,
    rooster_crest: bool,
}

const fn rgb(r: u8, g: u8, b: u8) -> Color {
    Color::Rgb(r, g, b)
}

const fn breed(
    body: Color,
    wing: Color,
    cheek: Color,
    comb: Color,
    beak: Color,
    eye: Color,
    rooster_crest: bool,
) -> Breed {
    Breed { body, wing, cheek, comb, beak, eye, rooster_crest }
}

/// Classic cream, golden buff, oat/chestnut, Rhode Island red, Australorp, cream-gold rooster.
const BREEDS: [Breed; 6] = [
    breed(rgb(255, 244, 207), rgb(233, 187, 123), rgb(255, 160, 139), rgb(226, 86, 68), rgb(245, 166, 56), rgb(47, 32, 37), false),
    breed(rgb(242, 206, 138), rgb(204, 148, 78), rgb(238, 134, 108), rgb(222, 82, 64), rgb(242, 164, 52), rgb(42, 28, 30), false),
    breed(rgb(236, 224, 202), rgb(166, 118, 86), rgb(232, 142, 120), rgb(218, 84, 68), rgb(238, 162, 58), rgb(40, 28, 32), false),
    breed(rgb(208, 124, 82), rgb(152, 78, 52), rgb(236, 146, 116), rgb(228, 78, 62), rgb(244, 174, 68), rgb(34, 22, 24), false),
    breed(rgb(92, 90, 98), rgb(138, 136, 148), rgb(176, 112, 106), rgb(222, 84, 68), rgb(238, 168, 64), rgb(242, 232, 210), false),
    breed(rgb(252, 238, 194), rgb(216, 162, 94), rgb(248, 152, 128), rgb(232, 76, 58), rgb(246, 168, 52), rgb(44, 30, 34), true),
];

impl Breed {
    pub fn for_workspace(seed: &str) -> Self {
        // FNV-1a 64-bit hash — stable across Rust versions and platforms.
        let mut h: u64 = 0xcbf29ce484222325;
        for b in seed.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        BREEDS[(h as usize) % BREEDS.len()]
    }
}

fn pixel(x: usize, y: usize, pose: Pose, breed: Breed) -> Color {
    let grid = match pose {
        Pose::Idle | Pose::Blink => &IDLE,
        Pose::Peck => &PECK,
        Pose::Alert => &ALERT,
        Pose::Nap => &NAP,
    };
    let mut ch = grid[y].as_bytes()[x];
    // Rooster variant adds one extra crest tooth on the top comb row.
    if breed.rooster_crest && pose != Pose::Peck && pose != Pose::Nap && y == 0 && x == 5 {
        ch = b'r';
    }
    match ch {
        b'k' if pose != Pose::Blink => breed.eye,
        b'w' | b'k' => breed.body,
        b's' => breed.wing,
        b'o' => breed.beak,
        b'r' => breed.comb,
        b'p' => breed.cheek,
        _ => Color::Reset,
    }
}

pub fn draw_row(buf: &mut Buffer, x0: u16, screen_y: u16, row: usize, pose: Pose, breed: Breed) {
    for x in 0..COLS {
        let a = pixel(x, row * 2, pose, breed);
        let b = pixel(x, row * 2 + 1, pose, breed);
        let Some(cell) = buf.cell_mut((x0 + x as u16, screen_y)) else {
            continue;
        };
        match (a, b) {
            (Color::Reset, Color::Reset) => continue,
            (Color::Reset, bottom) => cell.set_char('▄').set_fg(bottom),
            (top, bottom) => cell.set_char('▀').set_fg(top).set_bg(bottom),
        };
    }
}
