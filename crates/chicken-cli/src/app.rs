//! The fullscreen app: one owner for all UI state, fed by terminal input, engine events and
//! image decodes, drawing only when something changed.
//!
//! Layout, top to bottom: the focused pane's transcript, then its bottom stack (status line,
//! jobs line, composer with the footer label on its bottom rule). An overlay, if open, is drawn
//! over the transcript area (or the whole screen) and takes input first.
//!
//! Esc: close the overlay; else interrupt the focused thread's turn; else pop the pane stack.
//! Ctrl+C interrupts and arms quit (a second press within 2 s quits); Ctrl+D quits.
//! Ctrl+T (or `/agents`) lists subagents; one opens as a pushed pane over the main thread
//! (also by clicking its `└ agent-1` line), whose composer messages that agent (`app/agents.rs`).
//!
//! An engine turn borrows the engine mutably, so the loop drives it here with input and events
//! in the same `select!`; Vim (Ctrl+G) suspends the terminal while the turn keeps running.
mod agents;

use crate::images::{self, Gallery, Loaded};
use voice::Voice;
use crate::mascot;
use crate::term::{self, Progress, Term};
use crate::ui::agents::AgentDock;
use crate::ui::btw::{BtwPanel, BtwState};
use crate::ui::commands::CommandMenu;
use crate::ui::composer::ComposerView;
use crate::ui::expanded::ExpandedImage;
use crate::ui::footer::Footer;
use crate::ui::jobs::JobLog;
use crate::ui::models::ModelList;
use crate::ui::picker::ResumeOverlay;
use crate::ui::preview::ImagePreview;
use crate::ui::question::QuestionPrompt;
use crate::ui::queue::QueueLines;
use crate::ui::stash::StashLine;
use crate::ui::stats::StatsPanel;
use crate::ui::status::StatusLine;
use crate::ui::transcript::TranscriptView;
use crate::ui::usage::{UsageFetch, UsagePanel};
use crate::ui::{Action, Canvas, Component, Cx, Outcome, Overlay};
use anyhow::Result;
use chicken_core::engine::{Engine, EngineHandle, TurnReport, Wakeup};
use chicken_core::models::ModelInfo;
use chicken_core::session::{StashedMedia, StashedPrompt};
use chicken_core::types::{AgentEvent, AudioAttachment, ImageAttachment, ReasoningEffort};
use chicken_view::commands;
use chicken_view::models as view_models;
use chicken_view::tuning::WHEEL_ROWS;
use chicken_view::controls::QueueKind;
use chicken_view::draft::{Chip, sanitize};
use chicken_view::format::clean;
use chicken_view::{ImageRef, Session, Tone};
use crossterm::event::{
    Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton,
    MouseEventKind,
};
use futures_util::StreamExt;
use ratatui::layout::Rect;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

mod voice;

/// Frame interval while something animates (spinners, the breathing dot).
const TICK: Duration = Duration::from_millis(50);
const PAGE: i32 = 10;
const QUIT_WINDOW: Duration = Duration::from_secs(2);
const TOAST_WINDOW: Duration = Duration::from_secs(2);

/// Active in-TUI mouse drag selection `(col, row)` endpoints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Selection {
    anchor: (u16, u16),
    focus: (u16, u16),
    dragging: bool,
}

/// One screen: a session with its transcript and bottom stack. The main thread is the root;
/// a pushed pane (e.g. a subagent's live view) shows until Esc pops it.
pub struct Pane {
    pub session: Session,
    pub transcript: TranscriptView,
    pub composer: ComposerView,
    menu: CommandMenu,
    status: StatusLine,
    footer: Footer,
    preview: ImagePreview,
    /// The subagent this pane follows (activity ID); its session lives in the root's.
    pub agent: Option<String>,
}

impl Pane {
    pub fn new(banner: Option<String>) -> Self {
        Self {
            session: Session::new(),
            transcript: TranscriptView::new(banner),
            composer: ComposerView::default(),
            menu: CommandMenu::default(),
            status: StatusLine::default(),
            footer: Footer::default(),
            preview: ImagePreview::default(),
            agent: None,
        }
    }
}

/// What the loop must do after an input event; most input is handled in place.
enum Next {
    Stay,
    /// An idle composer submitted this raw draft.
    Send(String),
    EditDraft,
    /// User-initiated `/compact` between turns.
    Compact,
    /// Context full: go on past the ceiling.
    PastCeiling,
    /// Start a fresh thread in place (`/new`).
    NewThread,
    /// Leave this thread for another thread's session ID (`/resume` or closed chick).
    OpenThread(String),
    /// Confirmed exit (kill any remaining background tasks before leaving).
    Quit,
}

/// Why `chat` returned: leave chicken, start a fresh thread, or switch to another thread.
pub enum Exit {
    Quit,
    NewThread,
    OpenThread(String),
}

/// How the next turn starts.
enum Start {
    User(String, Vec<ImageAttachment>, Vec<AudioAttachment>),
    Wake(Wakeup),
}

#[derive(Default)]
struct Attachments {
    images: Vec<ImageAttachment>,
    audio: Vec<AudioAttachment>,
    shown: Vec<ImageRef>,
}

pub struct App {
    term: Term,
    /// Panes, root first; the last is focused.
    stack: Vec<Pane>,
    /// Cached chick panes so switching `main` ↔ chicks preserves each chat's draft & scroll.
    agent_panes: HashMap<String, Pane>,
    /// Persistent subagent dock underneath the prompt (`main` + every chick).
    dock: AgentDock,
    /// Active interactive question prompt from the `ask` tool (replaces composer while open).
    question: Option<QuestionPrompt>,
    /// Additional questions that arrived while one is already open.
    question_queue: VecDeque<QuestionPrompt>,
    overlay: Option<Box<dyn Overlay>>,
    gallery: Gallery,
    handle: EngineHandle,
    cwd: PathBuf,
    attachments: PathBuf,
    details: bool,
    focus: bool,
    quit_until: Option<(char, Instant)>,
    /// Confirmation prompt active when user tried to quit with background jobs/chicks running.
    quit_confirm: bool,
    reduced_motion: bool,
    /// Explicit Alt+Enter follow-ups, run after the current turn.
    followups: VecDeque<String>,
    intro: Instant,
    dirty: bool,
    last_draw: Instant,
    /// Voice-note recording and playback (`app/voice.rs`).
    voice: Voice,
    /// The models `/model` offers: the cached catalog, replaced by the live one once fetched.
    catalog: Vec<ModelInfo>,
    /// Where the background catalog fetch leaves its result.
    fresh_catalog: Arc<Mutex<Option<Vec<ModelInfo>>>>,
    home: PathBuf,
    /// Remember model and effort picks in `settings.json` (not in the offline demo).
    persist: bool,
    /// Mouse reporting is on (off with `CHICKEN_NO_MOUSE`).
    mouse: bool,
    /// The 1-row bottom bar directly underneath the composer rule (for click hit-testing).
    bottom_row: Option<u16>,
    /// Right-aligned footer badge columns `(start_x, end_x)` on `bottom_row` (clicks cycle effort).
    footer_cols: Option<(u16, u16)>,
    /// Last known terminal height, updated on draw & resize (avoids a syscall per keystroke).
    screen_height: u16,
    /// Whether the terminal window currently has OS focus (via `?1004` focus events).
    focused: bool,
    /// Screen rectangle of the active bottom-anchored overlay (clicks outside dismiss it).
    overlay_rect: Option<Rect>,
    /// Active mouse-drag text selection (highlighted on screen and copied on release).
    selection: Option<Selection>,
    /// Only the selected text needs to survive ratatui's frame buffer swap.
    selected_text: String,
    /// Brief notice shown right above the composer rule (e.g. `✓ Copied 30 lines`).
    toast: Option<(String, Instant)>,
    /// Prompts stashed on this thread via `Ctrl+S` (LIFO, persisted in `stash.json`).
    stash: Vec<StashedPrompt>,
    /// Tracks an untouched prompt just popped by `Ctrl+S` (`(raw_draft_text, remaining_to_cycle)`)
    /// so repeated `Ctrl+S` cycles through all stashed prompts instead of bouncing on the top one.
    stash_browse: Option<(String, usize)>,
    /// Screen row of the `› Stashed:` line drawn last frame, for click-to-restore.
    stash_row: Option<u16>,
    /// HTTP client for lightweight background calls (e.g. `gpt-6-luna` thread title generation).
    http: reqwest::Client,
    /// Current generated (or loaded) thread title, shown in the terminal window title & `/resume`.
    thread_title: Option<String>,
    /// Whether we already launched a background title-generation call for this thread.
    title_requested: bool,
    /// Delivers generated titles from the background `gpt-6-luna` task.
    title_tx: mpsc::UnboundedSender<String>,
    /// Shared live subscription usage fetch state for `/usage`.
    account_usage: Arc<Mutex<UsageFetch>>,
    /// Signals a redraw when a background `/usage` or `/btw` task updates.
    usage_tx: mpsc::UnboundedSender<()>,
    /// Cancels an in-flight `/btw` side-question stream when its card is dismissed.
    btw_cancel: Option<tokio::sync::watch::Sender<bool>>,
    /// Whether live macOS appearance polling should auto-switch light/dark theme.
    follow_os_theme: Arc<std::sync::atomic::AtomicBool>,
}

/// What `chat` needs beyond the engine: the model catalog and where settings live.
pub struct ChatOptions {
    pub catalog: Vec<ModelInfo>,
    pub home: PathBuf,
    pub http: reqwest::Client,
    /// Offline: no catalog fetch, nothing remembered.
    pub demo: bool,
    pub resumed: bool,
    pub verbose: bool,
    pub focus: bool,
}

impl App {
    fn pane(&mut self) -> &mut Pane {
        self.stack.last_mut().expect("the root pane is never popped")
    }

    fn root(&mut self) -> &mut Session {
        &mut self.stack[0].session
    }

    /// Show a pane over the current one; it gets keys and the screen until popped.
    pub fn push(&mut self, pane: Pane) {
        self.stack.push(pane);
        self.dirty = true;
    }

    fn note(&mut self, text: impl AsRef<str>, tone: Tone) {
        if let Some(id) = self.stack.last().and_then(|p| p.agent.clone())
            && let Some(agent) = self.stack[0].session.find_agent_mut(&id)
        {
            agent.session.note(text, tone);
        } else {
            self.root().note(text, tone);
        }
        self.dirty = true;
    }

    fn show_toast(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), Instant::now() + TOAST_WINDOW));
        self.dirty = true;
    }

    /// Count of active background tasks (running background commands, running chicks, and active loops).
    fn background_task_count(&self) -> usize {
        let jobs = self.stack[0].session.jobs.len();
        let loops = self.stack[0].session.loops.len();
        let chicks = self.stack[0]
            .session
            .all_agents()
            .iter()
            .filter(|(_, a)| a.status() == chicken_view::AgentStatus::Running)
            .count();
        jobs + loops + chicks
    }

    /// Ask to exit: immediate when no background tasks are running, else confirm y/n first.
    fn request_quit(&mut self) -> Next {
        if self.background_task_count() > 0 {
            self.quit_until = None;
            self.quit_confirm = true;
            self.dirty = true;
            Next::Stay
        } else {
            Next::Quit
        }
    }

    /// Cleanly terminate running background commands, chicks, and loops when the user confirms exit.
    async fn shutdown_background(&self) {
        self.handle.cancel_loop(None);
        self.handle.kill_background_jobs().await;
        for id in self.handle.agents() {
            if self.handle.agent_running(&id) {
                self.handle.close_agent(&id);
            }
        }
    }

    fn draw(&mut self) -> Result<()> {
        if !self.dirty {
            return Ok(());
        }
        self.dirty = false;
        let now = Instant::now();
        self.last_draw = now;
        let settings = self.handle.settings();
        let model = self.handle.model();
        let quit_armed = self
            .quit_until
            .and_then(|(k, t)| (now < t).then_some(k));
        let bg_count = self.background_task_count();
        if self.quit_confirm && bg_count == 0 {
            self.quit_confirm = false;
        }
        let quit_confirm = self.quit_confirm.then_some(bg_count);
        if self.toast.as_ref().is_some_and(|(_, until)| now >= *until) {
            self.toast = None;
        }
        let toast = self.toast.as_ref().map(|(msg, _)| msg.clone());
        let selection = self.selection;
        let mut selected_text = String::new();
        let recording = self.voice.view();
        // Disjoint borrows: components draw mutably while `Cx` reads the session.
        let Self {
            term,
            stack,
            dock,
            question,
            overlay,
            gallery,
            details,
            focus,
            reduced_motion,
            mouse,
            stash,
            ..
        } = self;
        let graphics = term.graphics();
        let (pane, root_session) = agents::focus(stack);
        let near = pane.composer.model.draft.chip_near_cursor();
        pane.preview.path = near.and_then(|i| match pane.composer.model.chips.get(i)? {
            Chip::Image(img) => Some(img.src.clone()),
            _ => None,
        });
        pane.preview.audio = near.and_then(|i| match pane.composer.model.chips.get(i)? {
            Chip::Audio(a) => Some(a.clone()),
            _ => None,
        });
        pane.composer.recording = recording;
        pane.menu.draft.clone_from(&pane.composer.model.draft.text);
        let Pane {
            session,
            transcript,
            composer,
            menu,
            status,
            footer,
            preview,
            agent,
        } = pane;
        let (session, root, agent) = agents::shown(session, agent.as_deref(), root_session);
        let yolo = self.handle.yolo();
        let mouse = *mouse;
        let mut bottom_row = None;
        let mut footer_cols = None;
        let mut stash_row = None;
        let mut screen_height = self.screen_height;
        let mut overlay_rect = None;
        term.draw(gallery, |area, canvas: &mut Canvas| {
            screen_height = area.height;
            let mut cx = Cx {
                now,
                session,
                settings,
                model: &model,
                gallery,
                graphics,
                details: *details,
                focus: *focus,
                yolo,
                dock_focused: dock.focused,
                quit_armed,
                quit_confirm,
                toast: toast.as_deref(),
                stash: stash.as_slice(),
                reduced_motion: *reduced_motion,
                screen_height: area.height,
                scrolled: transcript.scroll > 0,
                mouse,
                root,
                agent,
            };
            let mut queue = QueueLines;
            let mut stash_line = StashLine::default();
            // Above composer: queued steers, stashed prompt indicator, and `/` menu (0 rows when inactive).
            // While an `ask` question is active, it cleanly takes the composer's slot.
            // Below composer/question: status/footer bar, then the persistent subagent dock.
            let mut bottom: Vec<&mut dyn Component> = if let Some(q) = question.as_mut() {
                vec![q, status, dock]
            } else {
                vec![&mut queue, &mut stash_line, menu, composer, status, dock]
            };
            let status_idx = bottom.len() - 2;
            let heights: Vec<u16> = bottom.iter_mut().map(|c| c.height(area.width, &cx)).collect();
            let used = heights.iter().sum::<u16>().min(area.height);
            let main = Rect::new(area.x, area.y, area.width, area.height - used);
            let mut header = crate::ui::agents::AgentHeader;
            let head = header.height(area.width, &cx).min(main.height);
            header.render(Rect::new(main.x, main.y, main.width, head), canvas, &cx);
            let below = Rect::new(main.x, main.y + head, main.width, main.height - head);
            transcript.render(below, canvas, &cx);
            // Update `scrolled` after `transcript.render` clamps `scroll` to `max_scroll`
            // so collapsing details never leaves `↑ Scrolled` stuck on the bottom bar.
            cx.scrolled = transcript.scroll > 0;
            let mut y = main.bottom();
            for (idx, (c, h)) in bottom.iter_mut().zip(&heights).enumerate() {
                let h = (*h).min(area.bottom() - y);
                if idx == status_idx && h > 0 {
                    bottom_row = Some(y);
                    // Reserve the badge before laying out status, even on a narrow terminal.
                    footer.render(Rect::new(area.x, y, area.width, 1), canvas, &cx);
                    footer_cols = footer.hit_cols;
                    let width = footer_cols.map_or(area.width, |(x, _)| x - area.x);
                    c.render(Rect::new(area.x, y, width, h), canvas, &cx);
                } else {
                    c.render(Rect::new(area.x, y, area.width, h), canvas, &cx);
                }
                y += h;
            }
            stash_row = stash_line.row;
            preview.render(Rect::new(area.x, area.y, area.width, main.bottom()), canvas, &cx);
            if let Some(o) = overlay {
                let rect = if o.fullscreen() { area } else { main };
                // Overlays cover the transcript, so clear inline placements underneath them.
                canvas.placements.clear();
                canvas.cursor = None;
                o.render(rect, canvas, &cx);
                overlay_rect = canvas.overlay_rect;
            }
            if let Some(sel) = selection
                && sel.anchor != sel.focus
            {
                paint_selection(canvas.buf, area, sel.anchor, sel.focus);
                selected_text = term::extract_selection_from_buffer(canvas.buf, sel.anchor, sel.focus);
            }
        })?;
        self.selected_text = selected_text;
        self.bottom_row = bottom_row;
        self.footer_cols = footer_cols;
        self.stash_row = stash_row;
        self.screen_height = screen_height;
        self.overlay_rect = overlay_rect;
        self.sync_terminal_chrome();
        Ok(())
    }

    /// Keep Ghostty's window title (OSC 0) and native progress indicator (OSC 9;4) in sync.
    fn sync_terminal_chrome(&mut self) {
        let dir_name = self
            .cwd
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "chicken".into());
        let title = match &self.thread_title {
            Some(t) => format!("{t} · chicken"),
            None => format!("chicken · {dir_name}"),
        };
        let root = &self.stack[0].session;
        let active = root.is_running() || self.agents_running() || !root.jobs.is_empty();
        let trouble = root.open_stretch().is_some_and(|i| {
            matches!(
                root.items.get(i).map(|it| &it.block),
                Some(chicken_view::Block::Stretch(st)) if st.trouble()
            )
        });
        let progress = if trouble {
            Progress::Error
        } else if active {
            Progress::Working
        } else {
            Progress::Hidden
        };
        let _ = self.term.set_chrome(&title, progress);
    }

    /// Spawn a one-shot background `gpt-6-luna` request on the first prompt to title the thread.
    fn maybe_generate_title(&mut self, prompt: &str) {
        if !self.persist || self.title_requested || self.thread_title.is_some() {
            return;
        }
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return;
        }
        self.title_requested = true;
        let http = self.http.clone();
        let home = self.home.clone();
        let sid = self.handle.session_id();
        let prompt = trimmed.to_owned();
        let tx = self.title_tx.clone();
        tokio::spawn(async move {
            if let Ok(title) = chicken_core::wire::generate_thread_title(&http, &prompt).await {
                let _ = chicken_core::session::save_thread_title(&home, &sid, &title);
                let _ = tx.send(title);
            }
        });
    }

    /// When the loop must wake without input: the next animation frame, a held prose chunk or
    /// phase label, the intro mascot, the quit prompt expiring, a job's clock.
    fn deadline(&self) -> Option<Instant> {
        let now = Instant::now();
        let root = &self.stack[0];
        let pane = self.stack.last().expect("root pane");
        let active = root.session.is_running()
            || pane.session.is_running()
            || self.agents_running()
            || !root.session.jobs.is_empty();
        let cadence = if self.reduced_motion { Duration::from_secs(1) } else { TICK };
        [
            active.then(|| now + cadence),
            pane.session.deadline(),
            root.session.deadline(),
            self.quit_until.map(|(_, t)| t),
            self.toast.as_ref().map(|(_, until)| *until),
            mascot::CUES.get(root.transcript.pose).map(|c| self.intro + *c),
            (!pane.session.jobs.is_empty() || !root.session.loops.is_empty())
                .then(|| now + Duration::from_secs(1)),
            self.voice.deadline(now),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn timer(&mut self) {
        let now = Instant::now();
        for pane in &mut self.stack {
            pane.session.tick(now);
        }
        if self.quit_until.is_some_and(|(_, t)| now >= t) {
            self.quit_until = None;
        }
        let root = &mut self.stack[0];
        while mascot::CUES
            .get(root.transcript.pose)
            .is_some_and(|c| now >= self.intro + *c)
        {
            root.transcript.pose += 1;
        }
        self.voice_tick(now);
        self.dirty = true;
    }

    fn event(&mut self, ev: AgentEvent) {
        // The thread continues in a new session file: new attachments & title go beside it.
        if let AgentEvent::HandoffTriggered { new_session_id, .. }
        | AgentEvent::Compacted { new_session_id, .. } = &ev
        {
            self.attachments = session_attachments(new_session_id);
            if let Some(title) = &self.thread_title {
                let _ = chicken_core::session::save_thread_title(&self.home, new_session_id, title);
            }
            if self.persist && !self.stash.is_empty() {
                let _ = chicken_core::session::save_thread_stash(
                    &self.home,
                    new_session_id,
                    &self.stash,
                );
            }
        }
        // The engine reports only model switches; the first request names the model itself.
        if let AgentEvent::ModelRequestStarted { .. } = &ev {
            let slug = self.handle.model().slug;
            self.root().confirm_model(&slug);
        }
        match &ev {
            AgentEvent::QuestionRequested { id, questions } => {
                let prompt = QuestionPrompt::new(id.clone(), questions.clone());
                if self.question.is_none() {
                    self.dock.focused = false;
                    self.question = Some(prompt);
                } else {
                    self.question_queue.push_back(prompt);
                }
                if !self.focused {
                    let _ = self.term.notify("chicken has a question for you");
                }
            }
            AgentEvent::QuestionAnswered { id, .. } => {
                if self.question.as_ref().is_some_and(|q| q.id == *id) {
                    self.question = self.question_queue.pop_front();
                } else {
                    self.question_queue.retain(|q| q.id != *id);
                }
            }
            _ => {}
        }
        // A fragment still in the chunker only needs a status refresh at animation
        // cadence. Don't draw it twice: a ready word has its own earlier deadline.
        let now = Instant::now();
        let prose = self.root().prose_rev();
        self.root().apply_at(&ev, now);
        self.dirty |= !matches!(ev, AgentEvent::TextDelta { .. })
            || self.root().prose_rev() != prose
            || now.duration_since(self.last_draw) >= TICK;
    }

    fn loaded(&mut self, msg: Loaded) {
        match msg {
            Loaded::Thumb(path, result) => self.gallery.finish(path, result),
            Loaded::Clipboard(Ok(path)) => {
                if path.starts_with(&self.attachments) || path.starts_with(std::env::temp_dir()) {
                    let composer = &mut self.pane().composer.model;
                    let i = composer.add_image(path.clone(), path.clone(), "image/png");
                    composer.draft.insert_chip(i);
                    self.gallery.request(&path, None);
                    self.warn_modality("image");
                } else {
                    self.attach_file(path);
                }
            }
            Loaded::Clipboard(Err(e)) => self.note(format!("↳ {e}"), Tone::Muted),
        }
        self.dirty = true;
    }

    /// A pasted or dropped image file becomes a chip; the copy and the decode run elsewhere.
    fn attach_file(&mut self, src: PathBuf) {
        let Some(mime) = images::mime_for(&src) else {
            return;
        };
        let ext = src
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("png")
            .to_ascii_lowercase();
        let dir = self.attachments.clone();
        let composer = &mut self.pane().composer.model;
        let saved = images::attachment_path(&dir, composer.next_image_number(), &ext);
        let i = composer.add_image(src.clone(), saved.clone(), mime);
        composer.draft.insert_chip(i);
        let from = src.clone();
        tokio::task::spawn_blocking(move || std::fs::copy(from, saved));
        self.gallery.request(&src, None);
        self.warn_modality("image");
    }

    /// An image or voice note was attached: say so now if the model can't take it.
    pub(super) fn warn_modality(&mut self, modality: &str) {
        let model = self.handle.model();
        if !model.accepts(modality) {
            let what = if modality == "image" { "images" } else { "audio" };
            self.note(
                format!(
                    "↳ {} doesn't take {what} · /model to switch, or remove it",
                    model.display_name
                ),
                Tone::Accent,
            );
        }
    }

    /// The catalog, with the background fetch's result folded in once it has arrived.
    fn catalog(&mut self) -> &[ModelInfo] {
        if let Some(fresh) = self.fresh_catalog.lock().unwrap().take() {
            // The model in use may have gained levels or a bigger window: keep it current.
            let current = self.handle.model();
            if let Some(m) = fresh.iter().find(|m| m.slug == current.slug && **m != current) {
                self.handle.set_model(m.clone());
            }
            self.catalog = fresh;
        }
        &self.catalog
    }

    fn remember(&self) {
        if self.persist {
            crate::settings::save(
                &self.home,
                &crate::settings::Saved {
                    model: Some(self.handle.model().slug),
                    effort: Some(self.handle.settings().effort),
                    focus: Some(self.focus),
                },
            );
        }
    }

    /// `/model` always opens the model & effort picker (no name argument needed).
    fn model_command(&mut self) {
        let current = self.handle.model();
        let effort = self.handle.settings().effort;
        let picker = view_models::Picker::new(self.catalog(), &current);
        self.overlay = Some(Box::new(ModelList::new(picker, effort)));
    }

    /// `/copy [N]`: the last (or Nth last) reply of the focused thread, as Markdown.
    fn copy_command(&mut self, arg: &str) {
        let n: usize = match arg {
            "" => 1,
            a => match a.trim_start_matches('#').parse() {
                Ok(n) if n >= 1 => n,
                _ => {
                    self.note(format!("Unknown “{arg}” · /copy or /copy N"), Tone::Muted);
                    return;
                }
            },
        };
        let text = {
            let (pane, root) = agents::focus(&mut self.stack);
            let (session, _, _) = agents::shown(&pane.session, pane.agent.as_deref(), root);
            session
                .items
                .iter()
                .rev()
                .filter_map(|i| match &i.block {
                    chicken_view::Block::Assistant(t, _) => Some(t.clone()),
                    _ => None,
                })
                .nth(n - 1)
        };
        let Some(text) = text else {
            self.note("Nothing to copy yet", Tone::Muted);
            return;
        };
        let lines = text.trim_end().lines().count();
        match term::copy_to_clipboard(&text) {
            Ok(()) => self.show_toast(format!(
                "✓ Copied {lines} line{}",
                if lines == 1 { "" } else { "s" }
            )),
            Err(e) => self.note(format!("! Copy: {e:#}"), Tone::Error),
        }
    }

    /// `/loop [stop|cancel [id] | <interval> <prompt>]`: manage recurring wakeup loops.
    fn loop_command(&mut self, args: &str, running: bool) -> Next {
        let trimmed = args.trim();
        if trimmed.is_empty() {
            let loops = self.handle.list_loops();
            if loops.is_empty() {
                self.note(
                    "No active loops · /loop 5m check training run · /loop 1h20m check eval",
                    Tone::Muted,
                );
            } else {
                let mut lines = Vec::new();
                for l in loops {
                    let every = chicken_core::loops::format_interval(l.interval_secs);
                    let next = chicken_core::loops::format_countdown(l.secs_until_next());
                    lines.push(format!(
                        "↻ {} · every {every} (next in {next}) · {}",
                        l.id,
                        chicken_view::format::one_line(&l.prompt, 72)
                    ));
                }
                self.note(lines.join("\n"), Tone::Muted);
            }
            return Next::Stay;
        }

        let (first, rest) = trimmed
            .split_once(char::is_whitespace)
            .map(|(a, b)| (a, b.trim()))
            .unwrap_or((trimmed, ""));
        match first.to_ascii_lowercase().as_str() {
            "stop" | "off" | "cancel" | "clear" => {
                let id = (!rest.is_empty()).then_some(rest);
                let removed = self.handle.cancel_loop(id);
                if removed.is_empty() {
                    self.show_toast("No matching loops");
                } else {
                    let n = removed.len();
                    self.show_toast(format!(
                        "Stopped {n} loop{}",
                        if n == 1 { "" } else { "s" }
                    ));
                }
                return Next::Stay;
            }
            "list" => return self.loop_command("", running),
            _ => {}
        }

        let interval = match chicken_core::loops::parse_interval(first) {
            Ok(d) => d,
            Err(e) => {
                self.note(
                    format!("! {e} · try /loop 5m check training run or /loop stop"),
                    Tone::Error,
                );
                return Next::Stay;
            }
        };
        let prompt = if rest.is_empty() {
            "Check on progress and report any updates.".to_owned()
        } else {
            rest.to_owned()
        };
        let snap = self.handle.add_loop(interval, prompt.clone(), None);
        let every = chicken_core::loops::format_interval(snap.interval_secs);
        self.show_toast(format!("↻ Loop {} armed · every {every}", snap.id));
        // If the user gave a prompt and the thread is idle, run the first check right away too.
        if !rest.is_empty() && !running {
            return Next::Send(prompt);
        }
        Next::Stay
    }

    /// `/resume` opens a bottom-anchored thread picker for this directory.
    fn resume_command(&mut self) {
        if self.root().is_running() {
            self.note("↳ /resume runs between turns · Esc stops this one", Tone::Muted);
            return;
        }
        if self.background_task_count() > 0 {
            self.note(
                "↳ Background tasks are running · /kill first before switching threads",
                Tone::Muted,
            );
            return;
        }
        match chicken_core::session::recent_threads(&self.home, &self.cwd) {
            Ok(threads) if threads.is_empty() => {
                self.note("No saved threads in this directory yet", Tone::Muted);
            }
            Ok(threads) => {
                let current = self.handle.session_id();
                self.overlay = Some(Box::new(ResumeOverlay::new(threads, current)));
            }
            Err(e) => self.note(format!("! Resume: {e:#}"), Tone::Error),
        }
    }

    /// `/usage` opens the usage & subscription limits panel and triggers a fresh live fetch.
    fn usage_command(&mut self) {
        self.refresh_account_usage();
        self.overlay = Some(Box::new(UsagePanel::new(self.account_usage.clone())));
    }

    fn refresh_account_usage(&mut self) {
        if !self.persist {
            *self.account_usage.lock().unwrap() = UsageFetch::Demo;
            return;
        }
        *self.account_usage.lock().unwrap() = UsageFetch::Loading;
        let slot = self.account_usage.clone();
        let http = self.http.clone();
        let tx = self.usage_tx.clone();
        tokio::spawn(async move {
            let next = match chicken_core::usage::fetch_account_usage(&http).await {
                Ok(u) => UsageFetch::Ready(u),
                Err(e) => UsageFetch::Failed(format!("{e:#}")),
            };
            *slot.lock().unwrap() = next;
            let _ = tx.send(());
        });
    }

    /// `/btw <question>`: ephemeral side question against the cached thread context.
    fn btw_command(&mut self, args: &str) {
        let q = args.trim();
        if q.is_empty() {
            self.note("Usage: /btw <question> · asks a side question without touching thread history", Tone::Muted);
            return;
        }
        if let Some(prev) = self.btw_cancel.take() {
            let _ = prev.send(true);
        }
        let state = Arc::new(Mutex::new(BtwState::new(q.to_owned())));
        let (mut rx, cancel_tx) = self.handle.ask_btw(q.to_owned());
        self.btw_cancel = Some(cancel_tx);
        self.overlay = Some(Box::new(BtwPanel::new(state.clone())));
        let wake_tx = self.usage_tx.clone();
        tokio::spawn(async move {
            while let Some(ev) = rx.recv().await {
                {
                    let mut st = state.lock().unwrap();
                    match ev {
                        chicken_core::engine::BtwEvent::Delta(d) => st.answer.push_str(&d),
                        chicken_core::engine::BtwEvent::Done => st.done = true,
                        chicken_core::engine::BtwEvent::Error(e) => {
                            st.done = true;
                            st.error = Some(e);
                        }
                    }
                }
                let _ = wake_tx.send(());
            }
            {
                let mut st = state.lock().unwrap();
                st.done = true;
            }
            let _ = wake_tx.send(());
        });
    }

    /// A known slash command, at any time. `/compact` and `/new` need the engine between turns.
    fn run_command(&mut self, name: &str, args: &str, raw: String) -> Next {
        let running = self.root().is_running();
        match name {
            "/btw" => self.btw_command(args),
            "/fast" => self.fast_command(args),
            "/focus" => self.focus_command(args),
            "/yolo" => self.yolo_command(args),
            "/model" => self.model_command(),
            "/new" => {
                if running {
                    self.note("↳ /new runs between turns · Esc stops this one", Tone::Muted);
                } else if self.background_task_count() > 0 {
                    self.note(
                        "↳ Background tasks are running · /kill first before starting a new thread",
                        Tone::Muted,
                    );
                } else {
                    return Next::NewThread;
                }
            }
            "/resume" => self.resume_command(),
            "/loop" => return self.loop_command(args, running),
            "/stats" => self.overlay = Some(Box::new(StatsPanel)),
            "/usage" => self.usage_command(),
            "/theme" => self.theme_command(args),
            "/copy" => self.copy_command(args),
            "/voice" => self.toggle_recording(),
            "/agents" => return self.agent_action(Action::OpenAgents),
            "/quit" | "/exit" => return self.request_quit(),
            "/kill" if running => {
                // The engine is busy with the turn; the jobs table isn't.
                let handle = self.handle.clone();
                tokio::spawn(async move { handle.kill_background_jobs().await });
                self.note("Stopping background commands", Tone::Accent);
            }
            "/compact" => {
                if running {
                    self.note("↳ /compact runs between turns · Esc stops this one", Tone::Muted);
                } else {
                    return Next::Compact;
                }
            }
            _ => return Next::Send(raw),
        }
        Next::Stay
    }

    /// The image for `/image N` or Ctrl+O on a chip; without a number, the latest shown.
    fn expand_image(&mut self, n: Option<usize>) -> bool {
        let label = n.map(|n| format!("[Image #{n}]"));
        let pane = self.stack.last().expect("root pane");
        let chip = pane.composer.model.chips.iter().rev().find_map(|c| match c {
            Chip::Image(img) if label.as_ref().is_none_or(|l| *l == c.label()) => {
                Some((c.label(), img.src.clone()))
            }
            _ => None,
        });
        let shown = pane
            .session
            .image(label.as_deref())
            .map(|i| (i.label.clone(), i.path.clone()));
        let found = if n.is_some() { chip.or(shown) } else { shown.or(chip) };
        let Some((label, path)) = found else {
            return false;
        };
        self.gallery.request(&path, None);
        self.overlay = Some(Box::new(ExpandedImage { label, path }));
        true
    }

    fn restore_steers(&mut self) {
        let taken = self.handle.take_queued_steers();
        let mut pending = self.root().queue.remove_steers(&taken);
        if !pending.is_empty() {
            // The root owns these chips even if a subagent is focused on interruption.
            let composer = &mut self.stack[0].composer.model;
            if !composer.draft.text.is_empty() {
                pending.push(composer.take());
            }
            composer.set(&pending.join("\n\n"));
            self.show_toast("↳ Unsent notes returned to draft");
            return;
        }
        // No pending steers: if an explicit Alt+Enter follow-up is queued, pull the newest back.
        if let Some(raw) = self.followups.pop_back() {
            if let Some(i) = self
                .root()
                .queue
                .items
                .iter()
                .rposition(|q| q.kind == QueueKind::NextTurn)
            {
                self.root().queue.items.remove(i);
            }
            let composer = &mut self.stack[0].composer.model;
            let combined = if composer.draft.text.is_empty() {
                raw
            } else {
                format!("{raw}\n\n{}", composer.take())
            };
            composer.set(&combined);
            self.show_toast("↳ Follow-up returned to draft");
        }
    }

    /// Enter during a turn: steer it, or queue the draft as the next turn.
    fn submit_running(&mut self, raw: String, later: bool) {
        let text = self.pane().composer.model.expand(&raw);
        if later {
            self.root().queue.push(QueueKind::NextTurn, text);
            self.followups.push_back(raw);
            return;
        }
        let Some(media) = self.prepare_attachments(&raw) else { return };
        if self.handle.steer_media(&text, media.images, media.audio) {
            self.root().queue.push_steer(text, raw, media.shown);
        } else {
            self.pane().composer.model.set(&raw);
            self.note("↳ Turn closed. Note kept in draft.", Tone::Accent);
        }
    }

    /// Takes effect with the next model request (pending in the footer until then). Effort is
    /// not part of the prompt-cache fingerprint, so changing it mid-thread keeps the cache.
    fn set_effort(&mut self, effort: ReasoningEffort) {
        self.handle.update_settings(|s| s.effort = effort);
        self.remember();
        self.dirty = true;
    }

    /// Shift+Tab / bare `/effort`: the next of the current model's own levels.
    fn cycle_effort(&mut self) {
        let next = view_models::next_effort(self.handle.settings().effort, &self.handle.model());
        self.set_effort(next);
    }

    /// Shift+Up / Shift+Down: nudge reasoning effort up or down one level.
    fn step_effort(&mut self, delta: isize) {
        let current = self.handle.settings().effort;
        let next = view_models::step_effort(current, &self.handle.model(), delta);
        if next != current {
            self.set_effort(next);
        }
    }

    /// `/theme [auto|dark|light]`: switch color scheme, or toggle dark ↔ light when bare.
    fn theme_command(&mut self, arg: &str) {
        use std::sync::atomic::Ordering;
        match arg.trim().to_ascii_lowercase().as_str() {
            "" => {
                let next = !crate::ui::theme::is_light();
                self.follow_os_theme.store(false, Ordering::Relaxed);
                crate::ui::theme::set_light(next);
                self.show_toast(if next { "Theme: light" } else { "Theme: dark" });
            }
            "light" => {
                self.follow_os_theme.store(false, Ordering::Relaxed);
                crate::ui::theme::set_light(true);
                self.show_toast("Theme: light");
            }
            "dark" => {
                self.follow_os_theme.store(false, Ordering::Relaxed);
                crate::ui::theme::set_light(false);
                self.show_toast("Theme: dark");
            }
            "auto" => {
                self.follow_os_theme.store(true, Ordering::Relaxed);
                if let Some(light) = term::os_light_mode() {
                    crate::ui::theme::set_light(light);
                }
                let label = if crate::ui::theme::is_light() { "light" } else { "dark" };
                self.show_toast(format!("Theme: auto ({label})"));
            }
            _ => self.note(
                format!("Unknown “{arg}” · /theme, /theme dark, /theme light or /theme auto"),
                Tone::Muted,
            ),
        }
    }

    /// `/focus` toggles focus mode (zero receipts, pure chat + live `Working`); `/focus on|off`.
    fn focus_command(&mut self, arg: &str) {
        let next = match arg.trim().to_ascii_lowercase().as_str() {
            "" => !self.focus,
            "on" => true,
            "off" => false,
            _ => {
                self.note(
                    format!("Unknown “{arg}” · /focus, /focus on or /focus off"),
                    Tone::Muted,
                );
                return;
            }
        };
        self.focus = next;
        self.remember();
        self.show_toast(if next { "Focus mode on" } else { "Focus mode off" });
    }

    /// `/yolo` toggles the local credential fence mid-session; `/yolo on|off`.
    fn yolo_command(&mut self, arg: &str) {
        let next = match arg.trim().to_ascii_lowercase().as_str() {
            "" => !self.handle.yolo(),
            "on" => true,
            "off" => false,
            _ => {
                self.note(
                    format!("Unknown “{arg}” · /yolo, /yolo on or /yolo off"),
                    Tone::Muted,
                );
                return;
            }
        };
        self.handle.set_yolo(next);
        self.show_toast(if next {
            "YOLO mode on (credential fence off)"
        } else {
            "YOLO mode off (credential fence on)"
        });
    }

    /// `/fast` toggles fast mode (the `priority` service tier, billed higher); `/fast on|off`
    /// sets it. Like effort, it takes effect with the next request.
    fn fast_command(&mut self, arg: &str) {
        let fast = match arg.to_ascii_lowercase().as_str() {
            "" => !self.handle.settings().fast,
            "on" => true,
            "off" => false,
            _ => {
                self.note(format!("Unknown “{arg}” · /fast, /fast on or /fast off"), Tone::Muted);
                return;
            }
        };
        self.handle.update_settings(|s| s.fast = fast);
        let model = self.handle.model();
        if fast && !model.fast {
            self.note(
                format!("↳ {} has no fast tier; requests go out at normal speed", model.display_name),
                Tone::Muted,
            );
        } else {
            self.show_toast(if fast { "Fast mode on" } else { "Fast mode off" });
        }
    }

    /// Persist the thread's prompt stash to `<session_dir>/stash.json`.
    fn persist_stash(&self) {
        if !self.persist {
            return;
        }
        let sid = self.handle.session_id();
        let _ = chicken_core::session::save_thread_stash(&self.home, &sid, &self.stash);
    }

    /// `Ctrl+S`: stash a typed draft, pop the top stash when empty, or cycle through remaining
    /// stashed prompts on repeated `Ctrl+S` while the restored draft is untouched.
    /// Stashes stay parked across turns, quits, and `/resume` until explicitly restored.
    fn stash_or_pop(&mut self) {
        let draft_text = self.pane().composer.model.draft.text.clone();
        let has_draft = !draft_text.trim().is_empty();
        if has_draft {
            if let Some((saved, remaining)) = self.stash_browse.take()
                && saved == draft_text
            {
                let current = self.take_draft_as_stash();
                if remaining > 0
                    && let Some(next) = self.stash.pop()
                {
                    self.stash.insert(0, current);
                    self.restore_stashed_prompt(next);
                    let next_text = self.pane().composer.model.draft.text.clone();
                    let left = remaining - 1;
                    self.stash_browse = Some((next_text, left));
                    self.persist_stash();
                    self.show_toast(if left > 0 {
                        format!("Restored stash ({left} more · Ctrl+S next)")
                    } else {
                        "Restored oldest stash · Ctrl+S to re-stash".into()
                    });
                    return;
                }
                // Walked through every stashed item: put it back cleanly in original order.
                self.stash.insert(0, current);
                self.persist_stash();
                let n = self.stash.len();
                self.show_toast(if n > 1 {
                    format!("Returned to stash ({n})")
                } else {
                    "Stashed prompt".into()
                });
                return;
            }
            self.stash_browse = None;
            let entry = self.take_draft_as_stash();
            self.stash.push(entry);
            self.persist_stash();
            let n = self.stash.len();
            self.show_toast(if n > 1 {
                format!("Stashed prompt ({n})")
            } else {
                "Stashed prompt".into()
            });
        } else if let Some(entry) = self.stash.pop() {
            let left = self.stash.len();
            self.restore_stashed_prompt(entry);
            let restored_text = self.pane().composer.model.draft.text.clone();
            self.stash_browse = Some((restored_text, left));
            self.persist_stash();
            self.show_toast(if left > 0 {
                format!("Restored stash ({left} more · Ctrl+S next)")
            } else {
                "Restored stashed prompt".into()
            });
        } else {
            self.stash_browse = None;
            self.show_toast("Nothing to stash");
        }
    }

    /// Clicking the `› Stashed:` line pops the top stash (parking any draft at the bottom of the
    /// stash so repeated clicks cycle through every stashed prompt without losing anything).
    fn click_stash(&mut self) {
        let Some(top) = self.stash.pop() else {
            return;
        };
        if !self.pane().composer.model.draft.text.trim().is_empty() {
            let current = self.take_draft_as_stash();
            self.stash.insert(0, current);
        }
        let left = self.stash.len();
        self.restore_stashed_prompt(top);
        let restored_text = self.pane().composer.model.draft.text.clone();
        self.stash_browse = Some((restored_text, left));
        self.persist_stash();
        self.show_toast(if left > 0 {
            format!("Restored stash ({left} more · Ctrl+S next)")
        } else {
            "Restored stashed prompt".into()
        });
    }

    fn take_draft_as_stash(&mut self) -> StashedPrompt {
        let composer = &mut self.pane().composer.model;
        let raw = composer.take();
        let mut media = Vec::new();
        for img in composer.images_in(&raw) {
            let path = if img.saved.is_file() {
                img.saved.clone()
            } else {
                img.src.clone()
            };
            media.push(StashedMedia {
                label: format!("[Image #{}]", img.n),
                kind: "image".into(),
                path: path.display().to_string(),
                mime: img.mime.to_owned(),
                duration_ms: 0,
                bytes: 0,
            });
        }
        for a in composer.audio_in(&raw) {
            media.push(StashedMedia {
                label: format!("[Audio #{} {}]", a.n, a.clock()),
                kind: "audio".into(),
                path: a.path.display().to_string(),
                mime: String::new(),
                duration_ms: a.duration_ms,
                bytes: a.bytes,
            });
        }
        let text = composer.expand(&raw);
        StashedPrompt { text, media }
    }

    fn restore_stashed_prompt(&mut self, entry: StashedPrompt) {
        let mut text = entry.text;
        let mut thumb_paths = Vec::new();
        {
            let composer = &mut self.pane().composer.model;
            composer.set("");
            for m in entry.media {
                let p = PathBuf::from(&m.path);
                if !p.is_file() {
                    continue;
                }
                let chip_idx = match m.kind.as_str() {
                    "image" => {
                        let mime = images::mime_for(&p).unwrap_or("image/png");
                        thumb_paths.push(p.clone());
                        Some(composer.add_image(p.clone(), p, mime))
                    }
                    "audio" => Some(composer.add_audio(p, m.duration_ms, m.bytes)),
                    _ => None,
                };
                if let Some(idx) = chip_idx {
                    let marker = char::from_u32(0xF0000 + idx as u32)
                        .map(|c| c.to_string())
                        .unwrap_or_default();
                    if text.contains(&m.label) {
                        text = text.replacen(&m.label, &marker, 1);
                    } else {
                        if !text.is_empty() && !text.ends_with(' ') {
                            text.push(' ');
                        }
                        text.push_str(&marker);
                    }
                }
            }
            composer.set(&text);
        }
        for p in thumb_paths {
            self.gallery.request(&p, None);
        }
    }

    /// The one place actions take effect.
    fn act(&mut self, action: Action) -> Next {
        self.dirty = true;
        match action {
            Action::Submit { raw, .. } if commands::parse(&raw).is_some() => {
                let (cmd, args) = commands::parse(&raw).expect("checked");
                let args = args.to_owned();
                return self.run_command(cmd.name, &args, raw);
            }
            Action::Submit { raw, .. } if self.pane().agent.is_some() => {
                self.pane().transcript.scroll = 0;
                let id = self.pane().agent.clone().unwrap_or_default();
                return self.submit_to_agent(&id, &raw);
            }
            Action::Submit { raw, later } => {
                self.pane().transcript.scroll = 0;
                if self.root().is_running() {
                    self.submit_running(raw, later);
                } else {
                    return Next::Send(raw);
                }
            }
            Action::RestoreSteers if self.pane().agent.is_some() => {}
            Action::RestoreSteers => self.restore_steers(),
            Action::EditDraft => return Next::EditDraft,
            Action::StashOrPop => self.stash_or_pop(),
            Action::PasteImage => {
                let dir = self.attachments.clone();
                let n = self.pane().composer.model.next_image_number();
                self.gallery
                    .read_clipboard(images::attachment_path(&dir, n, "png"));
            }
            Action::ToggleDetails => self.details = !self.details,
            Action::ExpandImage(n) => {
                if !self.expand_image(n) {
                    self.note("No such image", Tone::Muted);
                }
            }
            Action::ToggleRecording => self.toggle_recording(),
            Action::PlayAudio(path) => self.play_audio(&path),
            Action::CompleteCommand { text, run } => {
                let composer = &mut self.pane().composer.model;
                composer.set(&text);
                if run {
                    let raw = composer.take();
                    return self.act(Action::Submit { raw, later: false });
                }
            }
            Action::PickModel(m, effort) => {
                self.overlay = None;
                let model_changed = m.slug != self.handle.model().slug;
                let clamped = m.clamp_effort(effort);
                let effort_changed = clamped != self.handle.settings().effort;
                if model_changed {
                    let display = m.display_name.clone();
                    self.handle.set_model(m);
                    self.handle.update_settings(|s| s.effort = clamped);
                    self.show_toast(format!("{display} · {}", clamped.as_wire()));
                    self.remember();
                } else if effort_changed {
                    self.set_effort(clamped);
                    self.show_toast(format!("Effort: {}", clamped.as_wire()));
                }
            }
            Action::AnswerQuestion { id, response } => {
                if self.question.as_ref().is_some_and(|q| q.id == id) {
                    self.question = self.question_queue.pop_front();
                } else {
                    self.question_queue.retain(|q| q.id != id);
                }
                self.handle.answer_question(&id, response);
            }
            Action::RefreshUsage => self.refresh_account_usage(),
            Action::CopyText(text) => {
                let lines = text.trim_end().lines().count();
                match term::copy_to_clipboard(&text) {
                    Ok(()) => self.show_toast(if lines > 1 {
                        format!("✓ Copied {lines} lines")
                    } else {
                        "✓ Copied".into()
                    }),
                    Err(e) => self.note(format!("! Copy: {e:#}"), Tone::Error),
                }
            }
            Action::Back => {
                if let Some(cancel) = self.btw_cancel.take() {
                    let _ = cancel.send(true);
                }
                if self.overlay.take().is_none() && self.stack.len() > 1 {
                    self.select_main();
                }
            }
            Action::OpenJob(id) => {
                let jobs = &self.stack[0].session.jobs;
                if !jobs.is_empty() {
                    self.overlay = Some(Box::new(JobLog::for_id(jobs, id.as_deref())));
                }
            }
            Action::KillJobs => {
                self.overlay = None;
                let handle = self.handle.clone();
                tokio::spawn(async move { handle.kill_background_jobs().await });
                self.note("Stopping background commands", Tone::Accent);
            }
            a @ (Action::FocusDock
            | Action::UnfocusDock
            | Action::SelectMain
            | Action::StopMain
            | Action::OpenAgents
            | Action::OpenAgent(_)
            | Action::StopAgent(_)
            | Action::CloseAgent(_)
            | Action::OpenThread(_)) => return self.agent_action(a),
        }
        Next::Stay
    }

    fn input(&mut self, event: Event) -> Next {
        let key = match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => k,
            Event::Paste(s) => {
                self.quit_until = None;
                self.selection = None;
                if self.overlay.is_none()
                    && let Some(q) = &mut self.question
                    && q.paste(&s)
                {
                    self.dirty = true;
                    return Next::Stay;
                }
                self.paste(&s);
                return Next::Stay;
            }
            Event::Mouse(m) => {
                match m.kind {
                    MouseEventKind::ScrollUp => {
                        self.selection = None;
                        if self.overlay.as_mut().is_some_and(|o| o.scroll(WHEEL_ROWS)) {
                            self.dirty = true;
                            return Next::Stay;
                        }
                        self.pane().transcript.scroll_by(WHEEL_ROWS);
                        self.dirty = true;
                        return Next::Stay;
                    }
                    MouseEventKind::ScrollDown => {
                        self.selection = None;
                        if self.overlay.as_mut().is_some_and(|o| o.scroll(-WHEEL_ROWS)) {
                            self.dirty = true;
                            return Next::Stay;
                        }
                        self.pane().transcript.scroll_by(-WHEEL_ROWS);
                        self.dirty = true;
                        return Next::Stay;
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        self.selection = Some(Selection {
                            anchor: (m.column, m.row),
                            focus: (m.column, m.row),
                            dragging: true,
                        });
                        self.dirty = true;
                        return Next::Stay;
                    }
                    MouseEventKind::Drag(MouseButton::Left) => {
                        if let Some(sel) = &mut self.selection
                            && sel.dragging
                        {
                            sel.focus = (m.column, m.row);
                            self.dirty = true;
                        }
                        return Next::Stay;
                    }
                    MouseEventKind::Up(MouseButton::Left) => {
                        let Some(mut sel) = self.selection.take() else {
                            return Next::Stay;
                        };
                        sel.dragging = false;
                        // Drag selection: keep highlight and copy to clipboard.
                        if sel.anchor != sel.focus {
                            let text = &self.selected_text;
                            self.selection = Some(sel);
                            if !text.is_empty() && term::copy_to_clipboard(text).is_ok() {
                                let n = text.lines().count();
                                let msg = if n > 1 {
                                    format!("✓ Copied {n} lines")
                                } else {
                                    "✓ Copied".into()
                                };
                                self.show_toast(msg);
                            }
                            self.dirty = true;
                            return Next::Stay;
                        }
                        // Plain click (no drag): overlay first, then transcript / chrome targets.
                        self.dirty = true;
                        if let Some(o) = &mut self.overlay {
                            match o.click(m.column, m.row) {
                                Outcome::Act(a) => return self.act(a),
                                Outcome::Handled => return Next::Stay,
                                Outcome::Ignored => {
                                    // Clicking outside a bottom-anchored overlay (including clicking
                                    // the jobs line again) cleanly dismisses it.
                                    let inside = self.overlay_rect.is_some_and(|r| {
                                        m.column >= r.x
                                            && m.column < r.right()
                                            && m.row >= r.y
                                            && m.row < r.bottom()
                                    });
                                    if !o.fullscreen() && !inside {
                                        return self.act(Action::Back);
                                    }
                                    return Next::Stay;
                                }
                            }
                        }
                        // Click on an active `ask` question card.
                        if let Some(q) = &mut self.question {
                            match q.click(m.column, m.row) {
                                Outcome::Act(a) => return self.act(a),
                                Outcome::Handled => return Next::Stay,
                                Outcome::Ignored => {}
                            }
                        }
                        // Click on the persistent subagent dock below the prompt.
                        match self.dock.click(m.row) {
                            Outcome::Act(a) => return self.act(a),
                            Outcome::Handled => return Next::Stay,
                            Outcome::Ignored => {}
                        }
                        // Click on an open `/` command menu row.
                        match self.pane().menu.click(m.row) {
                            Outcome::Act(a) => return self.act(a),
                            Outcome::Handled => return Next::Stay,
                            Outcome::Ignored => {}
                        }
                        // Unified bottom bar beneath the composer rule.
                        if self.stash_row == Some(m.row) {
                            self.click_stash();
                            return Next::Stay;
                        }
                        if self.bottom_row == Some(m.row) {
                            if let Some((x0, x1)) = self.footer_cols
                                && m.column >= x0
                                && m.column < x1
                            {
                                self.cycle_effort();
                                return Next::Stay;
                            }
                            if let Some(cols) = &self.pane().status.context_cols
                                && cols.contains(&m.column)
                            {
                                self.overlay = Some(Box::new(StatsPanel));
                                return Next::Stay;
                            }
                            if self.pane().transcript.scroll > 0 {
                                self.pane().transcript.scroll = 0;
                                return Next::Stay;
                            }
                            if !self.stack[0].session.jobs.is_empty() {
                                return self.act(Action::OpenJob(None));
                            }
                            if !self.stack[0].session.all_agents().is_empty() {
                                return self.act(Action::FocusDock);
                            }
                            return Next::Stay;
                        }
                        if let Some(id) = self.pane().transcript.agent_at(m.row) {
                            let id = id.to_owned();
                            return self.agent_action(Action::OpenAgent(id));
                        }
                        if let Some(id) = self.pane().transcript.job_at(m.row) {
                            let id = id.to_owned();
                            return self.act(Action::OpenJob(Some(id)));
                        }
                        if self.pane().transcript.toggle_image_at(m.column, m.row) {
                            return Next::Stay;
                        }
                        if let Some((label, path)) =
                            self.pane().transcript.image_at(m.column, m.row)
                        {
                            let label = label.to_owned();
                            let raw_path = path.to_path_buf();
                            let path = if raw_path.is_absolute() {
                                raw_path
                            } else {
                                self.cwd.join(raw_path)
                            };
                            self.gallery.request(&path, None);
                            self.overlay = Some(Box::new(ExpandedImage { label, path }));
                            return Next::Stay;
                        }
                        self.pane().transcript.toggle_stretch_at(m.row);
                        return Next::Stay;
                    }
                    _ => return Next::Stay,
                }
            }
            Event::Resize(_, h) => {
                self.screen_height = h;
                self.dirty = true;
                return Next::Stay;
            }
            Event::FocusGained => {
                self.focused = true;
                return Next::Stay;
            }
            Event::FocusLost => {
                self.focused = false;
                return Next::Stay;
            }
            _ => return Next::Stay,
        };
        self.dirty = true;
        // Cmd+C (in terminals reporting SUPER) copies an active drag selection without typing `c`.
        if key.code == KeyCode::Char('c')
            && key.modifiers.contains(KeyModifiers::SUPER)
            && let Some(sel) = self.selection
            && sel.anchor != sel.focus
        {
            let text = &self.selected_text;
            if !text.is_empty() && term::copy_to_clipboard(text).is_ok() {
                let n = text.lines().count();
                self.show_toast(if n > 1 {
                    format!("✓ Copied {n} lines")
                } else {
                    "✓ Copied".into()
                });
            }
            return Next::Stay;
        }
        self.selection = None;
        // Pending exit confirmation when background jobs/chicks are running: y kills & exits,
        // n / Esc aborts the exit.
        if self.quit_confirm {
            match key.code {
                KeyCode::Char('y' | 'Y') | KeyCode::Enter => {
                    self.quit_confirm = false;
                    return Next::Quit;
                }
                KeyCode::Char('n' | 'N') | KeyCode::Esc => {
                    self.quit_confirm = false;
                    return Next::Stay;
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.quit_confirm = false;
                    return Next::Stay;
                }
                _ => return Next::Stay,
            }
        }
        let armed = self
            .quit_until
            .take()
            .and_then(|(k, t)| (Instant::now() < t).then_some(k));
        if let Some(next) = self.context_choice(&key) {
            return next;
        }
        if let Some(next) = self.closed_agent_enter(&key) {
            return next;
        }
        if self.recording_key(&key) {
            return Next::Stay;
        }
        // Typing into the composer follows the transcript again.
        let typing = matches!(key.code, KeyCode::Char(_) | KeyCode::Enter | KeyCode::Backspace)
            && !key.modifiers.contains(KeyModifiers::CONTROL);
        if typing && self.overlay.is_none() && !self.dock.focused {
            self.pane().transcript.scroll = 0;
        }
        // The first keystroke of a message is the earliest sign a request is coming.
        let was_empty = self.pane().composer.model.draft.text.is_empty();
        let outcome = self.route(&key);
        if was_empty
            && !self.pane().composer.model.draft.text.is_empty()
            && self.stack.len() == 1
            && !self.root().is_running()
        {
            self.handle.warm();
        }
        match outcome {
            Outcome::Act(action) => self.act(action),
            Outcome::Handled => Next::Stay,
            Outcome::Ignored => self.global_key(&key, armed),
        }
    }

    /// `c` on an empty draft answers a context-full notice.
    fn context_choice(&mut self, key: &KeyEvent) -> Option<Next> {
        let root = &self.stack[0];
        if !root.session.context_full
            || root.session.is_running()
            || !root.composer.model.draft.text.is_empty()
            || self.overlay.is_some()
            || self.dock.focused
            || !key.modifiers.difference(KeyModifiers::SHIFT).is_empty()
        {
            return None;
        }
        match key.code {
            KeyCode::Char('c') => Some(Next::PastCeiling),
            _ => None,
        }
    }

    /// Overlay first, then the focused composer.
    fn route(&mut self, key: &KeyEvent) -> Outcome {
        let now = Instant::now();
        let settings = self.handle.settings();
        let model = self.handle.model();
        let yolo = self.handle.yolo();
        let height = self.screen_height.max(1);
        let Self {
            term,
            stack,
            dock,
            question,
            overlay,
            gallery,
            details,
            focus,
            reduced_motion,
            mouse,
            stash,
            ..
        } = self;
        let (pane, root_session) = agents::focus(stack);
        let (session, root, agent) =
            agents::shown(&pane.session, pane.agent.as_deref(), root_session);
        let cx = Cx {
            now,
            session,
            settings,
            model: &model,
            gallery,
            graphics: term.graphics(),
            details: *details,
            focus: *focus,
            yolo,
            dock_focused: dock.focused,
            quit_armed: None,
            quit_confirm: None,
            toast: None,
            stash: stash.as_slice(),
            reduced_motion: *reduced_motion,
            screen_height: height,
            scrolled: pane.transcript.scroll > 0,
            mouse: *mouse,
            root,
            agent,
        };
        match overlay {
            Some(o) => o.key(key, &cx),
            None if question.is_some() => question.as_mut().unwrap().key(key, &cx),
            None if dock.focused => dock.key(key, &cx),
            None => {
                pane.menu.draft.clone_from(&pane.composer.model.draft.text);
                match pane.menu.key(key, &cx) {
                    Outcome::Ignored => pane.composer.key(key, &cx),
                    taken => taken,
                }
            }
        }
    }

    /// Keys no component took.
    fn global_key(&mut self, key: &KeyEvent, armed: Option<char>) -> Next {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let running = self.root().is_running();
        match key.code {
            // An agent view: Esc goes back to the thread it came from.
            KeyCode::Esc if self.stack.len() > 1 => return self.act(Action::Back),
            KeyCode::Char('t') if ctrl => return self.act(Action::OpenAgents),
            KeyCode::Esc if running => self.handle.cancel(),
            KeyCode::Esc if self.overlay.is_none() && self.pane().transcript.scroll > 0 => {
                self.pane().transcript.scroll = 0;
            }
            KeyCode::Esc => return self.act(Action::Back),
            KeyCode::Down
                if key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
            {
                self.pane().transcript.scroll = 0;
            }
            KeyCode::Char('d') if ctrl => {
                if armed == Some('d') {
                    return self.request_quit();
                }
                self.quit_until = Some(('d', Instant::now() + QUIT_WINDOW));
            }
            KeyCode::Char('c') if ctrl => {
                if armed == Some('c') {
                    return self.request_quit();
                }
                if running {
                    self.handle.cancel();
                }
                self.quit_until = Some(('c', Instant::now() + QUIT_WINDOW));
            }
            KeyCode::BackTab => self.cycle_effort(),
            KeyCode::Up if key.modifiers == KeyModifiers::SHIFT => self.step_effort(1),
            KeyCode::Down if key.modifiers == KeyModifiers::SHIFT => self.step_effort(-1),
            KeyCode::PageUp => self.pane().transcript.scroll_by(PAGE),
            KeyCode::PageDown => self.pane().transcript.scroll_by(-PAGE),
            _ => {}
        }
        Next::Stay
    }

    fn paste(&mut self, s: &str) {
        self.dirty = true;
        if s.trim().is_empty() {
            // Some terminals paste nothing when the clipboard holds only an image.
            self.act(Action::PasteImage);
        } else if let Some(paths) = images::pasted_image_paths(s, &self.cwd) {
            for path in paths {
                self.attach_file(path);
            }
        } else {
            let cleaned = sanitize(s);
            let lines = cleaned.lines().count();
            if lines >= 8 || cleaned.chars().count() >= 600 {
                let composer = &mut self.pane().composer.model;
                let i = composer.add_paste(cleaned);
                composer.draft.insert_chip(i);
            } else {
                self.pane().composer.model.draft.insert(&cleaned);
            }
        }
    }

    /// The focused draft as plain text for Vim (chips as `[Image #N]` / `[Pasted text #N]`).
    fn draft_text(&mut self) -> String {
        let c = &self.pane().composer.model;
        c.expand_for_editor(&c.draft.text)
    }

    fn edited(&mut self, result: std::io::Result<Option<String>>) {
        self.dirty = true;
        match result {
            Ok(Some(text)) => {
                let composer = &mut self.pane().composer.model;
                let raw = composer.collapse(&text);
                composer.set(&raw);
            }
            Ok(None) => {}
            Err(e) => self.note(format!("! Vim: {e} · original draft kept"), Tone::Error),
        }
    }

    /// After a turn: settle the timeline and hand back what didn't reach the model.
    fn finish_turn(&mut self, result: &Result<TurnReport>) {
        self.root()
            .end_turn(result.as_ref().err().map(|e| format!("{e:#}")));
        self.restore_steers();
        self.root().queue.clear_steers();
        let clean_end = result.as_ref().is_ok_and(|r| !r.cancelled && !r.context_full);
        if !clean_end && !self.followups.is_empty() {
            let followups = self.followups.drain(..).collect::<Vec<_>>().join("\n\n");
            self.root().queue.clear_next_turn();
            let draft = &mut self.stack[0].composer.model.draft;
            draft.cursor = draft.text.len();
            if !draft.text.is_empty() {
                draft.insert("\n\n");
            }
            draft.insert(&followups);
            self.note("↳ Follow-ups returned to draft", Tone::Accent);
        }
        if let Ok(report) = result
            && !self.focused
            && !report.cancelled
            && report.elapsed_ms >= 15_000
        {
            let title = self.thread_title.as_deref().unwrap_or("chicken");
            let msg = match chicken_view::format::took(report.elapsed_ms) {
                Some(t) => format!("{title} finished ({t})"),
                None => format!("{title} finished"),
            };
            let _ = self.term.notify(&msg);
        }
        self.dirty = true;
    }

    /// Run a slash command (`None`), or turn the draft into a user turn.
    async fn command(&mut self, raw: &str) -> Option<Start> {
        let prompt = self.pane().composer.model.expand(raw);
        let cmd = prompt.trim();
        self.dirty = true;
        match cmd {
            "/kill" => {
                let n = self.handle.kill_background_jobs().await;
                self.note(format!("Stopped {n} background commands"), Tone::Accent);
                return None;
            }
            _ => {}
        }
        let media = self.prepare_attachments(raw)?;
        self.pane().transcript.scroll = 0;
        self.root().push_user(&prompt, media.shown);
        self.maybe_generate_title(&prompt);
        Some(Start::User(prompt, media.images, media.audio))
    }

    /// New messages and steers use the same encoding and modality checks. Never send
    /// just a label if an attachment can't be read: keep the entire editable draft.
    fn prepare_attachments(&mut self, raw: &str) -> Option<Attachments> {
        let composer = &self.pane().composer.model;
        let images = composer.images_in(raw);
        let audio = composer.audio_in(raw);
        let mut media = Attachments::default();
        if images.is_empty() && audio.is_empty() {
            return Some(media);
        }
        let model = self.handle.model();
        for (kind, what, present) in [
            ("image", "images", !images.is_empty()),
            ("audio", "audio", !audio.is_empty()),
        ] {
            if present && !model.accepts(kind) {
                self.pane().composer.model.set(raw);
                self.note(
                    format!("↳ {} doesn't take {what} · /model to switch, or remove it · draft kept", model.display_name),
                    Tone::Accent,
                );
                return None;
            }
        }
        for chip in images {
            match images::encode_attachment(&chip) {
                Ok(att) => {
                    media.images.push(att);
                    media.shown.push(ImageRef {
                        label: format!("[Image #{}]", chip.n),
                        path: chip.src,
                        link: chip.saved,
                        data_base64: None,
                    });
                }
                Err(e) => {
                    self.pane().composer.model.set(raw);
                    self.note(format!("! [Image #{}] {e:#} · draft kept", chip.n), Tone::Error);
                    return None;
                }
            }
        }
        for chip in audio {
            match voice::encode_audio(&chip) {
                Ok(att) => media.audio.push(att),
                Err(e) => {
                    self.pane().composer.model.set(raw);
                    self.note(format!("! [Audio #{}] {e:#} · draft kept", chip.n), Tone::Error);
                    return None;
                }
            }
        }
        Some(media)
    }
}

fn session_attachments(session_id: &str) -> PathBuf {
    chicken_core::auth::chicken_home()
        .join("sessions")
        .join(session_id)
        .join("attachments")
}

fn cwd_label(cwd: &Path) -> String {
    let label = std::env::var_os("HOME")
        .and_then(|home| cwd.strip_prefix(home).ok())
        .map_or_else(|| cwd.to_owned(), |p| Path::new("~").join(p));
    clean(&label.to_string_lossy()).replace('\n', " ")
}

/// Apply a warm selection background across cells between `(col, row)` endpoints.
fn paint_selection(buf: &mut ratatui::buffer::Buffer, area: Rect, a: (u16, u16), b: (u16, u16)) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let clamp = |(c, r): (u16, u16)| {
        (
            c.clamp(area.x, area.right() - 1),
            r.clamp(area.y, area.bottom() - 1),
        )
    };
    let (a, b) = (clamp(a), clamp(b));
    let ((c0, r0), (c1, r1)) = if (a.1, a.0) <= (b.1, b.0) {
        (a, b)
    } else {
        (b, a)
    };
    let style = ratatui::style::Style::new().bg(crate::ui::theme::select_bg());
    for row in r0..=r1 {
        let start_c = if row == r0 { c0 } else { area.x };
        let end_c = if row == r1 { c1 } else { area.right() - 1 };
        let rect = Rect::new(start_c, row, end_c - start_c + 1, 1);
        buf.set_style(rect, style);
    }
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

/// What ended the idle wait.
enum Idle {
    Send(String),
    Wake(Wakeup),
    Compact,
    PastCeiling,
    NewThread,
    OpenThread(String),
    Quit,
}

/// The interactive chat. Returns why it exited: quit, `/new`, or `/resume` / subagent thread.
pub async fn chat(
    engine: &mut Engine,
    handle: EngineHandle,
    mut events: mpsc::UnboundedReceiver<AgentEvent>,
    opts: ChatOptions,
) -> Result<Exit> {
    let fresh_catalog = Arc::new(Mutex::new(None));
    if !opts.demo {
        // Refresh the catalog quietly; `/model` picks it up when it lands.
        let (slot, http, home) = (fresh_catalog.clone(), opts.http.clone(), opts.home.clone());
        tokio::spawn(async move {
            if let Ok(models) = chicken_core::models::fetch_catalog(&http, &home).await {
                *slot.lock().unwrap() = Some(models);
            }
        });
    }
    let mouse = std::env::var_os("CHICKEN_NO_MOUSE").is_none();
    let (term, _restore) = Term::enter(mouse)?;
    let (initial_light, auto_follow_os) = term.detect_light_mode();
    crate::ui::theme::set_light(initial_light);
    let follow_os_theme = Arc::new(std::sync::atomic::AtomicBool::new(auto_follow_os));
    let (tx, mut theme_rx) = mpsc::unbounded_channel();
    {
        let follow = follow_os_theme.clone();
        tokio::spawn(async move {
            let mut last = initial_light;
            let poll = if cfg!(target_os = "macos") {
                Duration::from_secs(2)
            } else {
                Duration::from_secs(5)
            };
            // Startup already checked the OS; don't poll again until the first delay.
            loop {
                tokio::select! {
                    _ = tx.closed() => break, // also stop polling on /new or /resume
                    _ = tokio::time::sleep(poll) => {}
                }
                if !follow.load(std::sync::atomic::Ordering::Relaxed) {
                    continue;
                }
                if let Ok(Some(cur)) = tokio::task::spawn_blocking(term::os_light_mode).await
                    && cur != last
                {
                    last = cur;
                    if tx.send(cur).is_err() {
                        break;
                    }
                }
            }
        });
    }
    let (loaded_tx, mut loaded) = mpsc::unbounded_channel();
    let (title_tx, mut titles) = mpsc::unbounded_channel();
    let (usage_tx, mut usage_rx) = mpsc::unbounded_channel();
    let cwd = std::env::current_dir()?;
    let sid = engine.session_id().await;
    let saved_title = chicken_core::session::load_thread_title(&opts.home, &sid);
    let saved_stash = if opts.demo {
        Vec::new()
    } else {
        chicken_core::session::load_thread_stash(&opts.home, &sid)
    };
    let mut root = Pane::new(Some(cwd_label(&cwd)));
    let reduced_motion = std::env::var_os("CHICKEN_REDUCED_MOTION").is_some();
    if !reduced_motion {
        root.transcript.pose = 0;
    }
    let restored = root.session.restore(engine.history());
    // Loading usage discovers subagents by opening every local thread header.
    // A fresh UUID cannot have prior calls or children.
    if opts.resumed {
        let (prior_usage, prior_calls) = chicken_core::session::load_session_usage(&opts.home, &sid);
        if prior_calls > 0 {
            root.session.seed_usage(prior_usage, prior_calls);
        }
    }
    root.composer.model.skip_images(restored);
    root.composer
        .model
        .skip_audio(voice::restored_audio(engine.history()));
    handle.enable_question_ui();
    let account_usage = Arc::new(Mutex::new(if opts.demo {
        UsageFetch::Demo
    } else {
        UsageFetch::Loading
    }));
    let mut app = App {
        term,
        stack: vec![root],
        agent_panes: HashMap::new(),
        dock: AgentDock::default(),
        question: None,
        question_queue: VecDeque::new(),
        overlay: None,
        gallery: Gallery::new(loaded_tx),
        handle,
        attachments: session_attachments(&sid),
        cwd,
        details: opts.verbose,
        focus: opts.focus,
        quit_until: None,
        quit_confirm: false,
        reduced_motion,
        followups: VecDeque::new(),
        intro: Instant::now(),
        dirty: true,
        last_draw: Instant::now(),
        voice: Voice::default(),
        catalog: opts.catalog,
        fresh_catalog,
        home: opts.home,
        persist: !opts.demo,
        mouse,
        bottom_row: None,
        footer_cols: None,
        screen_height: crossterm::terminal::size().map_or(24, |s| s.1),
        focused: true,
        overlay_rect: None,
        selection: None,
        selected_text: String::new(),
        toast: None,
        stash: saved_stash,
        stash_browse: None,
        stash_row: None,
        http: opts.http,
        thread_title: saved_title,
        title_requested: false,
        title_tx,
        account_usage,
        usage_tx,
        btw_cancel: None,
        follow_os_theme,
    };
    crate::ui::highlight::preload();
    let mut keys = EventStream::new();
    loop {
        let idle = match app.followups.pop_front() {
            Some(raw) => {
                app.root().queue.next_turn_sent();
                Idle::Send(raw)
            }
            None => loop {
                app.draw()?;
                let deadline = app.deadline();
                tokio::select! {
                    biased;
                    input = keys.next() => {
                        let Some(Ok(input)) = input else { break Idle::Quit };
                        match app.input(input) {
                            Next::Stay => {}
                            Next::Send(raw) => break Idle::Send(raw),
                            Next::Quit => break Idle::Quit,
                            Next::NewThread => break Idle::NewThread,
                            Next::OpenThread(id) => break Idle::OpenThread(id),
                            Next::Compact => break Idle::Compact,
                            Next::PastCeiling => break Idle::PastCeiling,
                            Next::EditDraft => {
                                let text = app.draft_text();
                                let result = app.term.suspend(term::vim(&text)).await?;
                                app.edited(result);
                            }
                        }
                    }
                    // A background command exited or a subagent wrote: wake the model.
                    wake = engine.next_wakeup() => break Idle::Wake(wake),
                    Some(msg) = loaded.recv() => app.loaded(msg),
                    Some(title) = titles.recv() => {
                        app.thread_title = Some(title);
                        app.dirty = true;
                    }
                    Some(()) = usage_rx.recv() => {
                        app.dirty = true;
                    }
                    Some(light) = theme_rx.recv() => {
                        if crate::ui::theme::set_light(light) {
                            app.dirty = true;
                        }
                    }
                    Some(ev) = events.recv() => app.event(ev),
                    _ = sleep_until(deadline) => app.timer(),
                }
            },
        };
        app.stack[0].transcript.pose = mascot::CUES.len();
        let start = match idle {
            Idle::Quit => {
                app.shutdown_background().await;
                return Ok(Exit::Quit);
            }
            Idle::NewThread => return Ok(Exit::NewThread),
            Idle::OpenThread(id) => return Ok(Exit::OpenThread(id)),
            Idle::Send(raw) if matches!(raw.trim(), "/quit" | "/exit") => {
                app.shutdown_background().await;
                return Ok(Exit::Quit);
            }
            Idle::Send(raw) => match app.command(&raw).await {
                Some(start) => start,
                None => continue,
            },
            Idle::Wake(wake) => {
                app.root().apply_wakeup(&wake);
                Start::Wake(wake)
            }
            Idle::Compact => {
                app.show_toast("Compacting context…");
                app.draw()?;
                let res = engine.compact().await;
                while let Ok(ev) = events.try_recv() {
                    app.event(ev);
                }
                match res {
                    Ok(()) => {
                        app.root().context_full = false;
                        app.show_toast("✓ Context compacted");
                    }
                    Err(e) => app.note(format!("! Compact: {e:#}"), Tone::Error),
                }
                app.dirty = true;
                continue;
            }
            // The last request never went out; ask the model to carry on from its history.
            Idle::PastCeiling => {
                engine.allow_past_ceiling();
                app.note("↳ Continuing past the ceiling at 2× cost", Tone::Muted);
                Start::User("Continue.".into(), Vec::new(), Vec::new())
            }
        };
        app.root().begin_turn(Instant::now());
        app.dirty = true;
        let result = match start {
            Start::User(prompt, images, audio) => {
                let run = engine.run_turn_media(&prompt, images, audio);
                drive(&mut app, Box::pin(run), &mut keys, &mut events, &mut loaded, &mut titles, &mut usage_rx, &mut theme_rx).await?
            }
            Start::Wake(wake) => {
                let run = engine.run_wakeup_turn(&wake);
                drive(&mut app, Box::pin(run), &mut keys, &mut events, &mut loaded, &mut titles, &mut usage_rx, &mut theme_rx).await?
            }
        };
        let Some(result) = result else { return Ok(Exit::Quit) };
        app.finish_turn(&result);
    }
}

type Run<'a> = Pin<Box<dyn Future<Output = Result<TurnReport>> + 'a>>;

/// Drive one turn with live input: steers, Esc, scrolling and Vim keep working. `None`: the
/// user quit mid-turn.
async fn drive(
    app: &mut App,
    mut run: Run<'_>,
    keys: &mut EventStream,
    events: &mut mpsc::UnboundedReceiver<AgentEvent>,
    loaded: &mut mpsc::UnboundedReceiver<Loaded>,
    titles: &mut mpsc::UnboundedReceiver<String>,
    usage_rx: &mut mpsc::UnboundedReceiver<()>,
    theme_rx: &mut mpsc::UnboundedReceiver<bool>,
) -> Result<Option<Result<TurnReport>>> {
    let result = loop {
        app.draw()?;
        let deadline = app.deadline();
        tokio::select! {
            biased;
            result = &mut run => break result,
            input = keys.next() => {
                let next = match input {
                    Some(Ok(input)) => app.input(input),
                    _ => Next::Quit,
                };
                match next {
                    Next::Quit => {
                        app.handle.cancel();
                        app.shutdown_background().await;
                        let _ = run.await;
                        return Ok(None);
                    }
                    Next::EditDraft => {
                        let text = app.draft_text();
                        // Vim owns the TTY, but the model and its tools keep going.
                        let (edited, done) = {
                            let edit = app.term.suspend(term::vim(&text));
                            tokio::pin!(edit);
                            tokio::select! {
                                edited = &mut edit => (edited?, None),
                                result = &mut run => (edit.await?, Some(result)),
                            }
                        };
                        app.edited(edited);
                        if let Some(result) = done {
                            break result;
                        }
                    }
                    _ => {}
                }
            }
            Some(msg) = loaded.recv() => app.loaded(msg),
            Some(title) = titles.recv() => {
                app.thread_title = Some(title);
                app.dirty = true;
            }
            Some(()) = usage_rx.recv() => {
                app.dirty = true;
            }
            Some(light) = theme_rx.recv() => {
                if crate::ui::theme::set_light(light) {
                    app.dirty = true;
                }
            }
            Some(ev) = events.recv() => {
                app.event(ev);
                for _ in 0..63 {
                    let Ok(ev) = events.try_recv() else { break };
                    app.event(ev);
                }
            }
            _ = sleep_until(deadline) => app.timer(),
        }
    };
    while let Ok(ev) = events.try_recv() {
        app.event(ev);
    }
    Ok(Some(result))
}
