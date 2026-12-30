//! The fullscreen app: one owner for all UI state, fed by terminal input, engine events and
//! image decodes, drawing only when something changed.
//!
//! Layout, top to bottom: the focused pane's transcript, then its bottom stack (status line,
//! jobs line, composer with the footer label on its bottom rule). An overlay, if open, is drawn
//! over the transcript area (or the whole screen) and takes input first.
//!
//! Esc: close the overlay; else interrupt the focused thread's turn; else return to `main`.
//! Ctrl+C interrupts and arms quit (a second press within 2 s quits); Ctrl+D quits.
//! Ctrl+T (or `/agents`) focuses the subagent dock; selecting one opens its live view whose
//! composer messages that agent (`app/agents.rs`).
//!
//! An engine turn borrows the engine mutably, so the loop drives it here (`app/event_loop.rs`)
//! with input and events in the same `select!`; Vim (Ctrl+G) suspends the terminal while the
//! turn keeps running.
mod agents;
mod commands;
mod draw;
mod event_loop;
mod input;
mod voice;

pub use event_loop::chat;

use crate::diff::DiffTracker;
use crate::images::{self, Gallery, Loaded};
use crate::mascot;
use crate::term::{Progress, Term};
use crate::ui::agents::AgentDock;
use crate::ui::commands::CommandMenu;
use crate::ui::composer::ComposerView;
use crate::ui::footer::Footer;
use crate::ui::preview::ImagePreview;
use crate::ui::question::QuestionPrompt;
use crate::ui::status::StatusLine;
use crate::ui::transcript::TranscriptView;
use crate::ui::usage::UsageFetch;
use crate::ui::{Cx, Overlay};
use anyhow::Result;
use chicken_core::engine::{EngineHandle, TurnReport, Wakeup};
use chicken_core::models::ModelInfo;
use chicken_core::session::StashedPrompt;
use chicken_core::types::{AgentEvent, AudioAttachment, ImageAttachment};
use chicken_view::format::clean;
use chicken_view::{ImageRef, Session, Tone};
use ratatui::layout::Rect;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use voice::Voice;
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

/// One screen's UI state: transcript, composer, command menu, status/footer bars, preview.
pub struct Pane {
    pub transcript: TranscriptView,
    pub composer: ComposerView,
    menu: CommandMenu,
    status: StatusLine,
    footer: Footer,
    preview: ImagePreview,
}

impl Pane {
    pub fn new(banner: Option<String>) -> Self {
        Self {
            transcript: TranscriptView::new(banner),
            composer: ComposerView::default(),
            menu: CommandMenu::default(),
            status: StatusLine::default(),
            footer: Footer::default(),
            preview: ImagePreview::default(),
        }
    }
}

/// Who currently owns keyboard input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Focus {
    Overlay,
    Question,
    Dock,
    Composer,
}

/// What the loop must do after an event; most input is handled in place.
enum Next {
    Stay,
    Wake(Wakeup),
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
    /// Root thread's session (subagents live inside it).
    root_session: Session,
    /// Main chat pane.
    main_pane: Pane,
    /// Subagent activity ID currently viewed, or `None` when viewing `main`.
    active_agent: Option<String>,
    /// Cached chick panes so switching `main` ↔ chicks preserves each chat's draft & scroll.
    agent_panes: HashMap<String, Pane>,
    /// Persistent subagent dock underneath the prompt (`main` + every chick).
    dock: AgentDock,
    /// The first pending `ask` prompt replaces the composer until answered.
    questions: VecDeque<QuestionPrompt>,
    overlay: Option<Box<dyn Overlay>>,
    gallery: Gallery,
    handle: EngineHandle,
    cwd: PathBuf,
    attachments: PathBuf,
    details: bool,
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
    /// Async git-baselined workspace diffstat tracker (falls back to structured edits outside git).
    diff: DiffTracker,
}

/// The mutable components for a frame or input event, disjoint from the session in `cx`.
pub(super) struct Focused<'a> {
    cx: Cx<'a>,
    term: &'a mut Term,
    dock: &'a mut AgentDock,
    overlay: &'a mut Option<Box<dyn Overlay>>,
    question: Option<&'a mut QuestionPrompt>,
    transcript: &'a mut TranscriptView,
    composer: &'a mut ComposerView,
    menu: &'a mut CommandMenu,
    status: &'a mut StatusLine,
    footer: &'a mut Footer,
    preview: &'a mut ImagePreview,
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
}

impl App {
    pub(super) fn focus(&self) -> Focus {
        if self.overlay.is_some() {
            Focus::Overlay
        } else if !self.questions.is_empty() {
            Focus::Question
        } else if self.dock.focused {
            Focus::Dock
        } else {
            Focus::Composer
        }
    }

    pub(super) fn pane(&mut self) -> &mut Pane {
        if let Some(id) = &self.active_agent
            && let Some(p) = self.agent_panes.get_mut(id)
        {
            return p;
        }
        &mut self.main_pane
    }

    pub(super) fn pane_ref(&self) -> &Pane {
        if let Some(id) = &self.active_agent
            && let Some(p) = self.agent_panes.get(id)
        {
            return p;
        }
        &self.main_pane
    }

    fn shown_session(&self) -> (&Session, Option<&chicken_view::AgentView>) {
        if let Some(id) = self.active_agent.as_deref()
            && let Some(agent) = self.root_session.find_agent(id)
        {
            return (&agent.session, Some(agent));
        }
        (&self.root_session, None)
    }

    fn root(&mut self) -> &mut Session {
        &mut self.root_session
    }

    pub(super) fn note(&mut self, text: impl AsRef<str>, tone: Tone) {
        if let Some(id) = self.active_agent.clone()
            && let Some(agent) = self.root_session.find_agent_mut(&id)
        {
            agent.session.note(text, tone);
        } else {
            self.root_session.note(text, tone);
        }
        self.dirty = true;
    }

    pub(super) fn show_toast(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), Instant::now() + TOAST_WINDOW));
        self.dirty = true;
    }

    /// Count of active background tasks (running background commands, running chicks, and active loops).
    pub(super) fn background_task_count(&self) -> usize {
        let jobs = self.root_session.jobs.len();
        let loops = self.root_session.loops.len();
        let chicks = self
            .root_session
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
    async fn shutdown_background(&mut self) {
        self.cancel_btw();
        self.handle.cancel_loop(None);
        self.handle.kill_background_jobs().await;
        for id in self.handle.agents() {
            self.handle.close_agent(&id);
        }
    }

    /// Replace or clear the active overlay, cancelling any in-flight `/btw` stream.
    pub(super) fn set_overlay(&mut self, next: Option<Box<dyn Overlay>>) {
        self.cancel_btw();
        self.overlay = next;
    }

    fn cancel_btw(&mut self) {
        if let Some(cancel) = self.btw_cancel.take() {
            let _ = cancel.send(true);
        }
    }

    pub(super) fn components<'a>(&'a mut self, now: Instant, model: &'a ModelInfo) -> Focused<'a> {
        let pane = match &self.active_agent {
            Some(id) => self.agent_panes.get_mut(id).unwrap_or(&mut self.main_pane),
            None => &mut self.main_pane,
        };
        let (session, agent) = match self
            .active_agent
            .as_deref()
            .and_then(|id| self.root_session.find_agent(id))
        {
            Some(a) => (&a.session, Some(a)),
            None => (&self.root_session, None),
        };
        let root = &self.root_session;
        let cx = Cx {
            now,
            session,
            settings: self.handle.settings(),
            model,
            gallery: &self.gallery,
            graphics: self.term.graphics(),
            details: self.details,
            yolo: self.handle.yolo(),
            dock_focused: self.dock.focused,
            quit_armed: None,
            quit_confirm: None,
            toast: None,
            stash: &self.stash,
            reduced_motion: self.reduced_motion,
            screen_height: self.screen_height,
            scrolled: pane.transcript.scroll > 0,
            mouse: self.mouse,
            root,
            diffstat: self.diff.resolve(root.session_diffstat()),
            agent,
        };
        Focused {
            cx,
            term: &mut self.term,
            dock: &mut self.dock,
            overlay: &mut self.overlay,
            question: self.questions.front_mut(),
            transcript: &mut pane.transcript,
            composer: &mut pane.composer,
            menu: &mut pane.menu,
            status: &mut pane.status,
            footer: &mut pane.footer,
            preview: &mut pane.preview,
        }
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
        let root = &self.root_session;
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
        let root = &self.root_session;
        let (shown, _) = self.shown_session();
        let active = root.is_running()
            || shown.is_running()
            || self.agents_running()
            || !root.jobs.is_empty()
            || self.btw_cancel.is_some();
        let cadence = if self.reduced_motion { Duration::from_secs(1) } else { TICK };
        [
            active.then(|| now + cadence),
            shown.deadline(),
            root.deadline(),
            self.quit_until.map(|(_, t)| t),
            self.toast.as_ref().map(|(_, until)| *until),
            mascot::CUES
                .get(self.main_pane.transcript.pose)
                .map(|c| self.intro + *c),
            (!root.jobs.is_empty() || !root.loops.is_empty())
                .then(|| now + Duration::from_secs(1)),
            self.voice.deadline(now),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    fn timer(&mut self) {
        let now = Instant::now();
        self.root_session.tick(now);
        if self.quit_until.is_some_and(|(_, t)| now >= t) {
            self.quit_until = None;
        }
        while mascot::CUES
            .get(self.main_pane.transcript.pose)
            .is_some_and(|c| now >= self.intro + *c)
        {
            self.main_pane.transcript.pose += 1;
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
                if questions.is_empty() {
                    self.handle.answer_question(
                        id,
                        chicken_core::types::QuestionResponse {
                            answers: Vec::new(),
                            cancelled: true,
                            timed_out: false,
                        },
                    );
                } else {
                    if self.questions.is_empty() {
                        self.dock.focused = false;
                    }
                    self.questions.push_back(QuestionPrompt::new(id.clone(), questions.clone()));
                    if !self.focused {
                        let _ = self.term.notify("chicken has a question for you");
                    }
                }
            }
            AgentEvent::QuestionAnswered { id, .. } => self.finish_question(id),
            _ => {}
        }
        // A fragment still in the chunker only needs a status refresh at animation
        // cadence. Don't draw it twice: a ready word has its own earlier deadline.
        let now = Instant::now();
        let prose = self.root().prose_rev();
        self.diff.maybe_refresh(&ev);
        self.root().apply_at(&ev, now);
        self.dirty |= !matches!(ev, AgentEvent::TextDelta { .. })
            || self.root().prose_rev() != prose
            || now.duration_since(self.last_draw) >= TICK;
    }

    fn finish_question(&mut self, id: &str) {
        if self.questions.front().is_some_and(|q| q.id == id) {
            self.questions.pop_front();
        } else {
            self.questions.retain(|q| q.id != id);
        }
    }

    fn loaded(&mut self, msg: Loaded) -> Next {
        self.dirty = true;
        match msg {
            Loaded::Thumb(path, result) => self.gallery.finish(path, result),
            Loaded::Clipboard(i, result) => {
                match self
                    .gallery
                    .finish_clipboard(&mut self.main_pane.composer.model, i, result)
                {
                    Ok(()) => self.warn_modality("image"),
                    Err(e) => {
                        self.note(format!("↳ {e}"), Tone::Muted);
                    }
                }
                if self.active_agent.is_none()
                    && self.focus() == Focus::Composer
                    && let Some(action) = self.main_pane.composer.resume_submit(&self.gallery)
                {
                    return self.act(action);
                }
            }
        }
        Next::Stay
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
                },
            );
        }
    }

    /// After a turn: settle the timeline and hand back what didn't reach the model.
    fn finish_turn(&mut self, result: &Result<TurnReport>) {
        self.root()
            .end_turn(result.as_ref().err().map(|e| format!("{e:#}")));
        // Only restore unsent mid-turn steers here; keep Alt+Enter follow-ups intact for clean_end.
        self.restore_steers(false);
        self.root().queue.clear_steers();
        let clean_end = result.as_ref().is_ok_and(|r| !r.cancelled && !r.context_full);
        if !clean_end && !self.followups.is_empty() {
            let followups = self.followups.drain(..).collect::<Vec<_>>().join("\n\n");
            self.root().queue.clear_next_turn();
            let draft = &mut self.main_pane.composer.model.draft;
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

    /// Run a slash command (`None`), or turn the draft into a user turn (always on main).
    async fn command(&mut self, raw: &str) -> Option<Start> {
        let prompt = self.main_pane.composer.model.expand(raw);
        self.dirty = true;
        if prompt.trim() == "/kill" {
            let n = self.handle.kill_background_jobs().await;
            self.note(format!("Stopped {n} background commands"), Tone::Accent);
            return None;
        }
        let media = self.prepare_attachments(raw)?;
        self.main_pane.transcript.scroll = 0;
        self.root_session.push_user(&prompt, media.shown);
        self.maybe_generate_title(&prompt);
        Some(Start::User(prompt, media.images, media.audio))
    }

    /// New messages and steers use the same encoding and modality checks. Never send
    /// just a label if an attachment can't be read: keep the entire editable draft.
    fn prepare_attachments(&mut self, raw: &str) -> Option<Attachments> {
        let composer = &self.main_pane.composer.model;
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
                self.main_pane.composer.model.set(raw);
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
                    self.main_pane.composer.model.set(raw);
                    self.note(format!("! [Image #{}] {e:#} · draft kept", chip.n), Tone::Error);
                    return None;
                }
            }
        }
        for chip in audio {
            match voice::encode_audio(&chip) {
                Ok(att) => media.audio.push(att),
                Err(e) => {
                    self.main_pane.composer.model.set(raw);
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

