//! Action dispatch, keyboard/mouse/paste routing, and external editor integration.
use super::{App, Focus, Focused, Next, Selection, PAGE, QUIT_WINDOW};
use crate::images;
use crate::ui::expanded::ExpandedImage;
use crate::ui::jobs::JobLog;
use crate::ui::stats::StatsPanel;
use crate::ui::{Action, Component, Outcome};
use chicken_view::commands;
use chicken_view::draft::sanitize;
use chicken_view::tuning::WHEEL_ROWS;
use chicken_view::Tone;
use crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind,
};
use std::time::Instant;

impl App {
    /// The one place actions take effect.
    pub(super) fn act(&mut self, action: Action) -> Next {
        self.dirty = true;
        match action {
            Action::Submit { raw, later } => {
                if let Some((cmd, args)) = commands::parse(&raw) {
                    return self.run_command(cmd.name, args, &raw);
                }
                self.pane().transcript.scroll = 0;
                if let Some(id) = self.active_agent.clone() {
                    return self.submit_to_agent(&id, &raw);
                }
                if self.root().is_running() {
                    self.submit_running(raw, later);
                } else {
                    return Next::Send(raw);
                }
            }
            Action::RunShell(cmd) => {
                self.pane().transcript.scroll = 0;
                if self.active_agent.is_none() && !self.root().is_running() {
                    return Next::Shell(cmd);
                }
                self.show_toast("Wait for the current turn to finish before running !");
            }
            Action::RestoreSteers if self.active_agent.is_some() => {}
            Action::RestoreSteers => self.restore_steers(true),
            Action::EditDraft => {
                if self.is_pasting() {
                    self.show_toast("Finishing image paste…");
                    return Next::Stay;
                }
                return Next::EditDraft;
            }
            Action::StashOrPop => self.stash_or_pop(),
            Action::PasteImage => {
                if self.active_agent.is_some() {
                    self.show_toast("Images can only be pasted in main chat");
                } else {
                    let dir = self.attachments.clone();
                    self.gallery
                        .read_clipboard(&mut self.main_pane.composer.model, &dir);
                }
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
                self.set_overlay(None);
                let current_model = self.handle.model();
                let clamped = m.clamp_effort(effort);
                if m.provider != current_model.provider {
                    if self.root().is_running() {
                        self.note(
                            "↳ Wait for the current turn to finish before switching providers (Esc stops it)",
                            Tone::Muted,
                        );
                        return Next::Stay;
                    }
                    if self.background_task_count() > 0 {
                        let msg = self.background_block_hint("switching providers");
                        self.note(msg, Tone::Muted);
                        return Next::Stay;
                    }
                    self.remember_selection(&m.slug, clamped);
                    return Next::SwitchProvider(m, clamped);
                }
                let model_changed = m.slug != current_model.slug;
                let effort_changed = clamped != self.handle.settings().effort;
                if model_changed {
                    let display = m.display_name.clone();
                    self.handle.set_model(m);
                    self.set_effort(clamped);
                    self.show_toast(format!("{display} · {}", clamped.as_wire()));
                } else if effort_changed {
                    self.set_effort(clamped);
                    self.show_toast(format!("Effort: {}", clamped.as_wire()));
                }
            }
            Action::AnswerQuestion { id, response } => {
                self.finish_question(&id);
                self.handle.answer_question(&id, response);
            }
            Action::RefreshUsage => self.refresh_account_usage(),
            Action::CopyText(text) => self.copy_text(&text, false),
            Action::Back => {
                self.cancel_btw();
                if self.overlay.take().is_none() && self.active_agent.is_some() {
                    self.select_main();
                }
            }
            Action::FocusJobs => {
                if !matches!(self.focus(), Focus::Composer | Focus::Dock | Focus::Jobs) {
                    return Next::Stay;
                }
                self.dock.unfocus();
                self.jobs_focused = !self.root_session.jobs.is_empty();
            }
            Action::UnfocusJobs => {
                self.jobs_focused = false;
            }
            Action::OpenJob(id) => {
                self.jobs_focused = false;
                let jobs = &self.root_session.jobs;
                if !jobs.is_empty() {
                    let overlay = Box::new(JobLog::for_id(jobs, id.as_deref()));
                    self.set_overlay(Some(overlay));
                }
            }
            Action::KillJobs => {
                self.jobs_focused = false;
                self.set_overlay(None);
                self.stop_jobs();
            }
            a @ (Action::FocusDock
            | Action::UnfocusDock
            | Action::SelectMain
            | Action::StopMain
            | Action::OpenAgent(_)
            | Action::StopAgent(_)
            | Action::CloseAgent(_)
            | Action::OpenThread(_)) => return self.agent_action(a),
        }
        Next::Stay
    }

    /// Apply a coalesced scroll delta at terminal `row`, marking `dirty` only if anything moved
    /// or a selection was cleared.
    pub(super) fn scroll_delta(&mut self, row: u16, delta: i32) {
        if delta == 0 {
            return;
        }
        let had_selection = self.selection.take().is_some();
        let handled = match self.overlay.as_mut() {
            Some(o) => o.scroll(delta),
            None => self.questions.front_mut().is_some_and(|q| q.scroll_at(row, delta)),
        };
        let scrolled = if handled {
            true
        } else {
            self.pane().transcript.scroll_by(delta)
        };
        if scrolled {
            self.last_scroll = Some(Instant::now());
            self.dirty = true;
        } else if had_selection {
            self.dirty = true;
        }
    }

    pub(super) fn input(&mut self, event: Event) -> Next {
        let key = match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => k,
            Event::Paste(s) => {
                self.quit_until = None;
                self.selection = None;
                if self.overlay.is_none()
                    && let Some(q) = self.questions.front_mut()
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
                    MouseEventKind::ScrollUp | MouseEventKind::ScrollDown => {
                        let delta = if m.kind == MouseEventKind::ScrollUp {
                            WHEEL_ROWS
                        } else {
                            -WHEEL_ROWS
                        };
                        self.scroll_delta(m.row, delta);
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
                            self.selection = Some(sel);
                            self.copy_selection();
                            self.dirty = true;
                            return Next::Stay;
                        }
                        // Plain click (no drag): overlay first, then transcript / chrome targets.
                        self.dirty = true;
                        if self.quit_confirm {
                            return Next::Stay;
                        }
                        if let Some(o) = &mut self.overlay {
                            match o.click(m.column, m.row) {
                                Outcome::Act(a) => return self.act(a),
                                Outcome::Handled => return Next::Stay,
                                Outcome::Ignored => {
                                    // Clicking outside a bottom-anchored overlay (including clicking
                                    // the jobs line again) cleanly dismisses it.
                                    let inside = self.overlay_rect
                                        .is_some_and(|r| r.contains((m.column, m.row).into()));
                                    if !inside {
                                        return self.act(Action::Back);
                                    }
                                    return Next::Stay;
                                }
                            }
                        }
                        // Click on an active `ask` question card.
                        if let Some(q) = self.questions.front_mut() {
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
                        // Click on an open `/` command menu row or stash line (hidden during questions).
                        if self.questions.is_empty() {
                            match self.pane().menu.click(m.row) {
                                Outcome::Act(a) => return self.act(a),
                                Outcome::Handled => return Next::Stay,
                                Outcome::Ignored => {}
                            }
                            if self.pane_ref().stash_line.row == Some(m.row) {
                                self.click_stash();
                                return Next::Stay;
                            }
                        }
                        if self.bottom_row == Some(m.row) {
                            if let Some((x0, x1)) = self.pane_ref().footer.agents_cols
                                && m.column >= x0
                                && m.column < x1
                            {
                                return self.act(Action::FocusDock);
                            }
                            if let Some((x0, x1)) = self.pane_ref().footer.hit_cols
                                && m.column >= x0
                                && m.column < x1
                            {
                                self.cycle_effort();
                                return Next::Stay;
                            }
                            if let Some(cols) = &self.pane().status.context_cols
                                && cols.contains(&m.column)
                            {
                                self.set_overlay(Some(Box::new(StatsPanel)));
                                return Next::Stay;
                            }
                            if let Some(cols) = &self.pane().status.jobs_cols
                                && cols.contains(&m.column)
                            {
                                return self.act(Action::OpenJob(None));
                            }
                            if let Some(cols) = &self.pane().status.scroll_cols
                                && cols.contains(&m.column)
                                && self.pane().transcript.scroll > 0
                            {
                                self.pane().transcript.scroll = 0;
                                return Next::Stay;
                            }
                            if let Some(cols) = &self.pane().status.agents_cols
                                && cols.contains(&m.column)
                            {
                                return self.act(Action::FocusDock);
                            }
                            return Next::Stay;
                        }
                        if let Some(id) = self.pane().transcript.agent_at(m.row) {
                            let id = id.to_owned();
                            return self.agent_action(Action::OpenAgent(id));
                        }
                        if let Some(id) = self.pane().transcript.job_at(m.column, m.row) {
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
                            let path = path.to_path_buf();
                            let path = self.cwd.join(path);
                            self.gallery.request(&path, None);
                            self.set_overlay(Some(Box::new(ExpandedImage { label, path })));
                            return Next::Stay;
                        }
                        if let Some(target) = self
                            .pane()
                            .transcript
                            .link_at(m.column, m.row)
                            .cloned()
                        {
                            let is_zed = matches!(
                                &target,
                                crate::links::OpenTarget::ZedLocal { .. }
                            ) || matches!(
                                &target,
                                crate::links::OpenTarget::ExternalUrl(u) if u.starts_with("zed://")
                            );
                            std::thread::spawn(move || {
                                let _ = crate::links::open(&target);
                            });
                            if is_zed {
                                self.show_toast("Opening in Zed…");
                            }
                            return Next::Stay;
                        }
                        if self.pane().transcript.is_expand_row(m.row) {
                            return self.act(Action::ToggleDetails);
                        }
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
            self.copy_selection();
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
        if typing && self.focus() == Focus::Composer {
            self.pane().transcript.scroll = 0;
        }
        // The first keystroke of a message is the earliest sign a request is coming.
        let was_empty = self.pane_ref().composer.model.draft.text.is_empty();
        let outcome = self.route(&key);
        if was_empty
            && !self.pane_ref().composer.model.draft.text.is_empty()
            && !self.pane_ref().composer.shell_mode
            && self.active_agent.is_none()
            && !self.root_session.is_running()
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
    pub(super) fn context_choice(&mut self, key: &KeyEvent) -> Option<Next> {
        if self.active_agent.is_some()
            || !self.root_session.context_full
            || self.root_session.is_running()
            || !self.main_pane.composer.model.draft.text.is_empty()
            || self.focus() != Focus::Composer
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
    pub(super) fn route(&mut self, key: &KeyEvent) -> Outcome {
        let model = self.handle.model();
        let Focused { mut cx, overlay, question, status, dock, menu, composer, .. } =
            self.components(Instant::now(), &model);
        cx.screen_height = cx.screen_height.max(1);
        if let Some(o) = overlay {
            return o.key(key, &cx);
        }
        if let Some(q) = question {
            return q.key(key, &cx);
        }
        if cx.jobs_focused {
            return status.key(key, &cx);
        }
        if dock.focused {
            return dock.key(key, &cx);
        }
        menu.draft.clone_from(&composer.model.draft.text);
        match menu.key(key, &cx) {
            Outcome::Ignored => composer.key(key, &cx),
            taken => taken,
        }
    }

    /// Keys no component took.
    pub(super) fn global_key(&mut self, key: &KeyEvent, armed: Option<char>) -> Next {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let running = self.root().is_running();
        match key.code {
            // An agent view: Esc goes back to the thread it came from.
            KeyCode::Esc if self.active_agent.is_some() => return self.act(Action::Back),
            KeyCode::Char('t') if ctrl => return self.act(Action::FocusDock),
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
            KeyCode::Char(c @ ('c' | 'd')) if ctrl => {
                if armed == Some(c) {
                    return self.request_quit();
                }
                if c == 'c' && running {
                    self.handle.cancel();
                }
                self.quit_until = Some((c, Instant::now() + QUIT_WINDOW));
            }
            KeyCode::BackTab => self.cycle_effort(),
            KeyCode::Up if key.modifiers == KeyModifiers::SHIFT => self.step_effort(1),
            KeyCode::Down if key.modifiers == KeyModifiers::SHIFT => self.step_effort(-1),
            KeyCode::PageUp => {
                let page = ((self.screen_height as i32) / 2).max(PAGE);
                if self.pane().transcript.scroll_by(page) {
                    self.last_scroll = Some(Instant::now());
                }
            }
            KeyCode::PageDown => {
                let page = ((self.screen_height as i32) / 2).max(PAGE);
                if self.pane().transcript.scroll_by(-page) {
                    self.last_scroll = Some(Instant::now());
                }
            }
            _ => {}
        }
        Next::Stay
    }

    pub(super) fn paste(&mut self, s: &str) {
        self.dirty = true;
        if s.trim().is_empty() {
            // Some terminals paste nothing when the clipboard holds only an image.
            self.act(Action::PasteImage);
        } else if let Some(paths) = images::pasted_image_paths(s, &self.cwd) {
            if self.active_agent.is_some() {
                self.show_toast("Images can only be attached in main chat");
                return;
            }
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
    pub(super) fn draft_text(&mut self) -> String {
        let c = &self.pane().composer.model;
        c.expand_for_editor(&c.draft.text)
    }

    pub(super) fn edited(&mut self, result: std::io::Result<Option<String>>) {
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
}
