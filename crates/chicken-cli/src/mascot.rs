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

impl Breed {
    pub fn for_workspace(seed: &str) -> Self {
        // FNV-1a 64-bit hash — stable across Rust versions and platforms.
        let mut h: u64 = 0xcbf29ce484222325;
        for b in seed.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        match h % 6 {
            // Classic warm cream hen
            0 => Self {
                body: Color::Rgb(255, 244, 207),
                wing: Color::Rgb(233, 187, 123),
                cheek: Color::Rgb(255, 160, 139),
                comb: Color::Rgb(226, 86, 68),
                beak: Color::Rgb(245, 166, 56),
                eye: Color::Rgb(47, 32, 37),
                rooster_crest: false,
            },
            // Golden buff hen
            1 => Self {
                body: Color::Rgb(242, 206, 138),
                wing: Color::Rgb(204, 148, 78),
                cheek: Color::Rgb(238, 134, 108),
                comb: Color::Rgb(222, 82, 64),
                beak: Color::Rgb(242, 164, 52),
                eye: Color::Rgb(42, 28, 30),
                rooster_crest: false,
            },
            // Speckled oat & chestnut hen
            2 => Self {
                body: Color::Rgb(236, 224, 202),
                wing: Color::Rgb(166, 118, 86),
                cheek: Color::Rgb(232, 142, 120),
                comb: Color::Rgb(218, 84, 68),
                beak: Color::Rgb(238, 162, 58),
                eye: Color::Rgb(40, 28, 32),
                rooster_crest: false,
            },
            // Russet Rhode Island hen
            3 => Self {
                body: Color::Rgb(208, 124, 82),
                wing: Color::Rgb(152, 78, 52),
                cheek: Color::Rgb(236, 146, 116),
                comb: Color::Rgb(228, 78, 62),
                beak: Color::Rgb(244, 174, 68),
                eye: Color::Rgb(34, 22, 24),
                rooster_crest: false,
            },
            // Midnight Australorp hen (charcoal-plum with warm sheen)
            4 => Self {
                body: Color::Rgb(92, 90, 98),
                wing: Color::Rgb(138, 136, 148),
                cheek: Color::Rgb(176, 112, 106),
                comb: Color::Rgb(222, 84, 68),
                beak: Color::Rgb(238, 168, 64),
                eye: Color::Rgb(242, 232, 210),
                rooster_crest: false,
            },
            // Cream-gold rooster with extra crest pixel
            _ => Self {
                body: Color::Rgb(252, 238, 194),
                wing: Color::Rgb(216, 162, 94),
                cheek: Color::Rgb(248, 152, 128),
                comb: Color::Rgb(232, 76, 58),
                beak: Color::Rgb(246, 168, 52),
                eye: Color::Rgb(44, 30, 34),
                rooster_crest: true,
            },
        }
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
