//! Terminal components. Each one draws itself from the view model and turns input into
//! `Action`s; none of them touch an engine. The app shell (`crate::app`) owns layout, focus,
//! the view stack and the engines, and applies every action in one place (`App::act`).
//!
//! Adding a component:
//! 1. Create `ui/<name>.rs` with a struct implementing [`Component`]: `height` for how many rows
//!    it wants at a width (0 hides it), `render` to draw into the area it is given, and `key` if
//!    it takes input. Register the module below.
//! 2. Read what it shows from [`Cx`] (add a field there if the data is new; `App::cx` fills it),
//!    and return an [`Action`] for anything with effects outside the component (add a variant
//!    and handle it in `App::act`).
//! 3. Place it. Bottom-stack components (between the transcript and the composer) go in
//!    `Pane::bottom` in `app.rs`, top to bottom. Something that takes over input while open
//!    implements [`Overlay`] and is opened by setting `App::overlay` from an action. A whole new
//!    screen (e.g. one subagent's live view) is a `Pane` pushed onto `App::stack`; Esc pops it.
//!
//! Keys go to the overlay first, then the focused pane's `/` menu (while it shows), then its
//! composer, then `App::global_key`.
pub mod agents;
pub mod blocks;
pub mod btw;
pub mod commands;
pub mod composer;
pub mod expanded;
pub mod footer;
pub mod highlight;
pub mod jobs;
mod live;
pub mod markdown;
pub mod models;
mod panel;
pub mod picker;
pub mod preview;
pub mod question;
pub mod queue;
pub mod stash;
pub mod stats;
pub mod status;
pub mod stretch;
pub mod theme;
pub mod transcript;
pub mod usage;
pub mod wrap;

use crate::images::{Gallery, Graphics};
use chicken_core::engine::Settings;
use chicken_core::models::ModelInfo;
use chicken_view::{AgentView, Session};
use crossterm::event::KeyEvent;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use std::path::PathBuf;
use std::time::Instant;

/// Read-only context for one frame or one input event.
pub struct Cx<'a> {
    pub now: Instant,
    /// The session the focused pane shows.
    pub session: &'a Session,
    /// The engine settings the next request will use, for the thread that owns this pane.
    pub settings: Settings,
    /// The model the next request will use, for that thread.
    pub model: &'a ModelInfo,
    pub gallery: &'a Gallery,
    pub graphics: Graphics,
    /// Ctrl+O: every step of each stretch, intermediate progress updates, and job commands.
    pub details: bool,
    /// `--yolo` / `/yolo`: local sandbox and internet fence disabled.
    pub yolo: bool,
    /// The focused composer is in `!` shell mode.
    pub shell_mode: bool,
    /// Keyboard focus is currently on the background commands bar below the composer.
    pub jobs_focused: bool,
    /// Keyboard focus is currently in the subagent dock below the composer.
    pub dock_focused: bool,
    pub quit_armed: Option<char>,
    /// When set, user tried to exit while N background tasks (jobs/chicks) are still running.
    pub quit_confirm: Option<usize>,
    /// Transient notice shown right above the composer's top rule (e.g. `✓ Copied 30 lines`).
    pub toast: Option<&'a str>,
    /// Prompts stashed on this thread via `Ctrl+S` (LIFO, oldest first).
    pub stash: &'a [chicken_core::session::StashedPrompt],
    pub reduced_motion: bool,
    pub screen_height: u16,
    /// The focused transcript is scrolled away from the bottom.
    pub scrolled: bool,
    /// Mouse reporting is on (clicks and the wheel reach the app).
    pub mouse: bool,
    /// The main thread's session (subagents at every depth hang off it).
    pub root: &'a Session,
    /// Working directory of this thread (used to resolve clickable relative file links).
    pub cwd: &'a std::path::Path,
    /// The subagent the focused pane shows, if it is an agent view.
    pub agent: Option<&'a AgentView>,
}

/// A clickable label to wrap in an OSC 8 hyperlink after the frame is drawn.
#[derive(Clone, PartialEq, Debug)]
pub struct Link {
    pub x: u16,
    pub y: u16,
    pub text: String,
    pub url: String,
    pub fg: Option<ratatui::style::Color>,
    pub underlined: bool,
}

/// A protocol image (Kitty/iTerm2) to place over a cell rectangle after the frame is drawn.
#[derive(Clone, PartialEq, Debug)]
pub struct Placement {
    pub id: u32,
    pub path: PathBuf,
    /// The cells it covers. When it is partly scrolled away, only the rows that show.
    pub rect: Rect,
    /// Rows of the image above `rect`.
    pub skip: u16,
    /// Rows the whole image takes.
    pub rows: u16,
}

/// The frame being drawn plus what ratatui can't express: links, protocol images, the cursor.
pub struct Canvas<'a> {
    pub buf: &'a mut Buffer,
    pub links: Vec<Link>,
    pub placements: Vec<Placement>,
    pub cursor: Option<(u16, u16)>,
    /// Screen rectangle occupied by an active bottom-anchored overlay, so clicks outside dismiss it.
    pub overlay_rect: Option<Rect>,
}

impl<'a> Canvas<'a> {
    pub fn new(buf: &'a mut Buffer) -> Self {
        Self {
            buf,
            links: Vec::new(),
            placements: Vec::new(),
            cursor: None,
            overlay_rect: None,
        }
    }
}

/// Everything a component can ask for. Applied by `App::act`.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Enter in the composer: the raw draft (chip markers intact). Alt+Enter sets `later`.
    Submit { raw: String, later: bool },
    /// Enter in `!` shell mode: run this shell command locally and add its output to history.
    RunShell(String),
    /// Up on the first row: pull queued steers back into the draft.
    RestoreSteers,
    /// Ctrl+G: edit the draft in Vim.
    EditDraft,
    /// Ctrl+S: stash the current draft (if non-empty) or pop the top stashed prompt (if empty).
    StashOrPop,
    /// Ctrl+V: read an image from the clipboard.
    PasteImage,
    ToggleDetails,
    /// Show an image fullscreen: a label number, or the latest.
    ExpandImage(Option<usize>),
    /// Ctrl+R (or `/voice`): start recording a voice note, or stop and attach it.
    ToggleRecording,
    /// Ctrl+O on an audio chip: play it back.
    PlayAudio(PathBuf),
    /// Down at bottom of composer (or Up from top of dock): focus the background commands bar.
    FocusJobs,
    /// Esc / Up from background commands bar: return keyboard focus to the composer.
    UnfocusJobs,
    /// Ctrl+T (or `/agents`) or Down at bottom of composer: focus the subagent dock below the prompt.
    FocusDock,
    /// Esc / Up from top of dock: return keyboard focus to the composer.
    UnfocusDock,
    /// Switch active chat back to the main thread (`main`).
    SelectMain,
    /// Stop the main thread's running turn (from the dock).
    StopMain,
    /// Show one subagent's live view (by activity ID).
    OpenAgent(String),
    /// Stop a subagent's running turn; it stays and can be messaged.
    StopAgent(String),
    /// End a subagent for good.
    CloseAgent(String),
    /// Leave this thread and continue a closed subagent's thread (by session ID).
    OpenThread(String),
    /// Peek at a running background job's log tail (by job ID, or the first job if `None`).
    OpenJob(Option<String>),
    /// Kill all running background jobs (from the job log peek overlay).
    KillJobs,
    /// The `/` menu picked a command: replace the draft with `text`, and submit it if `run`.
    CompleteCommand { text: String, run: bool },
    /// The picker chose a model and effort: use both from the next request.
    PickModel(ModelInfo, chicken_core::types::ReasoningEffort),
    /// The user answered (or skipped) an active `ask` tool question prompt.
    AnswerQuestion {
        id: String,
        response: chicken_core::types::QuestionResponse,
    },
    /// Re-fetch Codex subscription usage bars while `/usage` is open.
    RefreshUsage,
    /// Copy arbitrary text to the clipboard (e.g. `c` inside `/btw`).
    CopyText(String),
    /// Close the overlay or pop the top pane.
    Back,
}

/// What a component did with an input event.
#[derive(Debug, PartialEq)]
pub enum Outcome {
    /// Not for this component; offer it to the next one.
    Ignored,
    /// Consumed; redraw.
    Handled,
    Act(Action),
}

pub trait Component {
    /// Rows wanted at this width. Zero hides the component.
    fn height(&mut self, _width: u16, _cx: &Cx) -> u16 {
        0
    }
    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx);
    fn key(&mut self, _key: &KeyEvent, _cx: &Cx) -> Outcome {
        Outcome::Ignored
    }
}

/// A layer drawn over the transcript area that takes input first while open.
pub trait Overlay: Component {
    /// Left click (without dragging) while this overlay is open. Default ignores it.
    fn click(&mut self, _col: u16, _row: u16) -> Outcome {
        Outcome::Ignored
    }
    /// Mouse wheel scroll while this overlay is open (`delta > 0` scrolls up).
    fn scroll(&mut self, _delta: i32) -> bool {
        false
    }
}

#[cfg(test)]
pub(crate) fn with_test_cx<R>(session: &Session, run: impl FnOnce(&mut Cx) -> R) -> R {
    let model = chicken_core::models::ModelInfo::default_model();
    let gallery = Gallery::new(tokio::sync::mpsc::unbounded_channel().0);
    let mut cx = Cx {
        now: Instant::now(),
        session,
        settings: Settings {
            effort: model.default_effort,
            summary_mode: chicken_core::types::ReasoningSummaryMode::Off,
            fast: false,
        },
        model: &model,
        gallery: &gallery,
        graphics: Graphics::Halfblocks,
        details: false,
        yolo: false,
        shell_mode: false,
        jobs_focused: false,
        dock_focused: false,
        quit_armed: None,
        quit_confirm: None,
        toast: None,
        stash: &[],
        reduced_motion: true,
        screen_height: 24,
        scrolled: false,
        mouse: true,
        root: session,
        cwd: std::path::Path::new("/tmp"),
        agent: None,
    };
    run(&mut cx)
}
