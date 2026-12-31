//! Terminal-agnostic view model for chicken frontends.
//!
//! `Session` reduces an engine's `AgentEvent` stream into a timeline of blocks (prose,
//! stretches of tool calls, images, notes), background jobs, the current phase of the model,
//! applied settings and nested subagent sessions. `Draft`/`Composer` model the input box with
//! atomic attachment chips. `tuning` holds the display thresholds and glyphs. Nothing here
//! draws.
pub mod activity;
pub mod chunker;
pub mod commands;
pub mod controls;
pub mod draft;
pub mod format;
pub mod models;
pub mod session;
pub mod stretch;
pub mod tuning;

pub use session::{
    AgentStatus, AgentView, Applied, Block, FilesDisplay, Fresh, ImageRef, Item, Job, NowState,
    NowStep, QuestionEntry, QuestionOutcome, Session, Tone, Turn, Voice,
};
pub use stretch::{Outcome, Step, Stretch};
