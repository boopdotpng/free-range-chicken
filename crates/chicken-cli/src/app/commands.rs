//! Slash commands, effort/theme/mode toggles, prompt stash, and copy helpers.
use super::{App, Next};
use crate::term;
use crate::ui::Action;
use crate::ui::btw::{BtwPanel, BtwState};
use crate::ui::expanded::ExpandedImage;
use crate::ui::models::ModelList;
use crate::ui::picker::ResumeOverlay;
use crate::ui::stats::StatsPanel;
use crate::ui::usage::{UsageFetch, UsagePanel};
use chicken_core::session::{StashedMedia, StashedPrompt};
use chicken_core::types::ReasoningEffort;
use chicken_view::draft::Chip;
use chicken_view::models as view_models;
use chicken_view::Tone;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

impl App {
    /// `/model` always opens the model & effort picker (no name argument needed).
    pub(super) fn model_command(&mut self) {
        let current = self.handle.model();
        let effort = self.handle.settings().effort;
        let picker = view_models::Picker::new(self.catalog(), &current);
        self.set_overlay(Some(Box::new(ModelList::new(picker, effort))));
    }

    /// `/copy [N]`: the last (or Nth last) reply of the focused thread, as Markdown.
    pub(super) fn copy_command(&mut self, arg: &str) {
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
        let (session, _) = self.shown_session();
        let text = session
            .items
            .iter()
            .rev()
            .filter_map(|i| match &i.block {
                chicken_view::Block::Assistant(t, _) => Some(t),
                _ => None,
            })
            .nth(n - 1)
            .cloned();
        let Some(text) = text else {
            self.note("Nothing to copy yet", Tone::Muted);
            return;
        };
        self.copy_text(&text, true);
    }

    pub(super) fn copy_text(&mut self, text: &str, count_single: bool) {
        match term::copy_to_clipboard(text) {
            Ok(()) => self.copied(text.trim_end().lines().count(), count_single),
            Err(e) => self.note(format!("! Copy: {e:#}"), Tone::Error),
        }
    }

    pub(super) fn copy_selection(&mut self) {
        let text = &self.selected_text;
        if !text.is_empty() && term::copy_to_clipboard(text).is_ok() {
            self.copied(text.lines().count(), false);
        }
    }

    pub(super) fn copied(&mut self, lines: usize, count_single: bool) {
        if lines > 1 || count_single {
            self.show_toast(format!("✓ Copied {lines} line{}", if lines == 1 { "" } else { "s" }));
        } else {
            self.show_toast("✓ Copied");
        }
    }

    /// `/loop [stop|cancel [id] | <interval> <prompt>]`: manage recurring wakeup loops.
    pub(super) fn loop_command(&mut self, args: &str) -> Next {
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
            "list" => return self.loop_command(""),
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
        if rest.is_empty() {
            self.note(
                "Usage: /loop <interval> <prompt> · e.g. /loop 5m check training run",
                Tone::Muted,
            );
            return Next::Stay;
        }
        let prompt = rest.to_owned();
        let snap = self.handle.add_loop(interval, prompt, None);
        let every = chicken_core::loops::format_interval(snap.interval_secs);
        self.show_toast(format!("↻ Loop {} armed · every {every}", snap.id));
        Next::Stay
    }

    /// `/resume` opens a bottom-anchored thread picker for this folder (Ctrl+A shows all folders).
    pub(super) fn resume_command(&mut self) {
        match chicken_core::session::all_threads(&self.home) {
            Ok(threads) if threads.is_empty() => {
                self.note("No saved threads yet", Tone::Muted);
            }
            Ok(threads) => {
                let current = self.handle.session_id();
                self.set_overlay(Some(Box::new(ResumeOverlay::new(
                    threads,
                    self.cwd.clone(),
                    current,
                ))));
            }
            Err(e) => self.note(format!("! Resume: {e:#}"), Tone::Error),
        }
    }

    /// `/usage` opens the usage & subscription limits panel and triggers a fresh live fetch.
    pub(super) fn usage_command(&mut self) {
        self.refresh_account_usage();
        self.set_overlay(Some(Box::new(UsagePanel::new(self.account_usage.clone()))));
    }

    pub(super) fn refresh_account_usage(&mut self) {
        if !self.persist {
            *self.account_usage.lock().unwrap() = UsageFetch::Demo;
            return;
        }
        *self.account_usage.lock().unwrap() = UsageFetch::Loading;
        let slot = self.account_usage.clone();
        let http = self.http.clone();
        let tx = self.usage_tx.clone();
        let handle = self.handle.clone();
        tokio::spawn(async move {
            let next = match handle.account_usage(&http).await {
                Ok(u) => UsageFetch::Ready(u),
                Err(e) => UsageFetch::Failed(format!("{e:#}")),
            };
            *slot.lock().unwrap() = next;
            let _ = tx.send(());
        });
    }

    /// `/btw <question>`: ephemeral side question against the cached thread context.
    pub(super) fn btw_command(&mut self, args: &str) {
        let q = args.trim();
        if q.is_empty() {
            self.note("Usage: /btw <question> · asks a side question without touching thread history", Tone::Muted);
            return;
        }
        let (mut rx, cancel_tx) = self.handle.ask_btw(q.to_owned());
        if let Some(prev) = self.btw_cancel.take() {
            let _ = prev.send(true);
        }
        let state = Arc::new(Mutex::new(BtwState::new(q.to_owned())));
        self.set_overlay(Some(Box::new(BtwPanel::new(state.clone()))));
        self.btw_cancel = Some(cancel_tx);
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
    pub(super) fn run_command(&mut self, name: &str, args: &str, raw: &str) -> Next {
        let running = self.root().is_running();
        match name {
            "/btw" => self.btw_command(args),
            "/fast" | "/yolo" => self.toggle_command(name, args),
            "/model" => self.model_command(),
            "/new" | "/resume" | "/compact" if running => {
                self.note(format!("↳ {name} runs between turns · Esc stops this one"), Tone::Muted);
            }
            "/new" | "/resume" if self.background_task_count() > 0 => {
                let action = if name == "/new" { "starting a new thread" } else { "switching threads" };
                let msg = self.background_block_hint(action);
                self.note(msg, Tone::Muted);
            }
            "/new" => return Next::NewThread,
            "/compact" => return Next::Compact,
            "/resume" => self.resume_command(),
            "/loop" => return self.loop_command(args),
            "/stats" => self.set_overlay(Some(Box::new(StatsPanel))),
            "/usage" => self.usage_command(),
            "/theme" => self.theme_command(args),
            "/copy" => self.copy_command(args),
            "/voice" => self.toggle_recording(),
            "/agents" => return self.agent_action(Action::FocusDock),
            "/quit" | "/exit" => return self.request_quit(),
            "/kill" if !args.trim().is_empty() => {
                self.note("Usage: /kill · stops all running background shell commands", Tone::Muted);
            }
            "/kill" if running => self.stop_jobs(),
            "/kill" => return Next::KillJobs,
            _ => return Next::Send(raw.to_owned()),
        }
        Next::Stay
    }

    // The engine may be busy with a turn; the jobs table isn't.
    pub(super) fn stop_jobs(&mut self) {
        if self.root_session.jobs.is_empty() {
            self.note("No background commands running", Tone::Muted);
            return;
        }
        let handle = self.handle.clone();
        tokio::spawn(async move { handle.kill_background_jobs().await });
        self.note("Stopping background commands", Tone::Accent);
    }

    /// The image for `/image N` or Ctrl+O on a chip; without a number, the latest shown.
    pub(super) fn expand_image(&mut self, n: Option<usize>) -> bool {
        let label = n.map(|n| format!("[Image #{n}]"));
        let (shown_session, _) = self.shown_session();
        let chip = self
            .pane_ref()
            .composer
            .model
            .chips
            .iter()
            .rev()
            .find_map(|c| match c {
                Chip::Image(img) if label.as_ref().is_none_or(|l| *l == c.label()) => {
                    Some((c.label(), img.src.clone()))
                }
                _ => None,
            });
        let shown = shown_session
            .image(label.as_deref())
            .map(|i| (i.label.clone(), i.path.clone()));
        let found = if n.is_some() { chip.or(shown) } else { shown.or(chip) };
        let Some((label, path)) = found else {
            return false;
        };
        self.gallery.request(&path, None);
        self.set_overlay(Some(Box::new(ExpandedImage { label, path })));
        true
    }

    pub(super) fn restore_steers(&mut self, include_followup: bool) {
        let taken = self.handle.take_queued_steers();
        let mut pending = self.root().queue.remove_steers(&taken);
        let message = if pending.is_empty() {
            if !include_followup {
                return;
            }
            // No pending steers: pull back the newest explicit Alt+Enter follow-up instead.
            let Some(raw) = self.root().queue.pop_next_turn_back() else { return };
            pending.push(raw);
            "↳ Follow-up returned to draft"
        } else {
            "↳ Unsent notes returned to draft"
        };
        // The root owns these chips even if a subagent is focused on interruption.
        let composer = &mut self.main_pane.composer.model;
        if !composer.draft.text.is_empty() {
            pending.push(composer.take());
        }
        if let [one] = pending.as_slice() {
            composer.set(one);
        } else {
            composer.set(&pending.join("\n\n"));
        }
        self.show_toast(message);
    }

    /// Enter during a turn: steer it, or queue the draft as the next turn.
    pub(super) fn submit_running(&mut self, raw: String, later: bool) {
        let text = self.pane().composer.model.expand(&raw);
        if later {
            self.root().queue.push_next_turn(text, raw);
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
    pub(super) fn set_effort(&mut self, effort: ReasoningEffort) {
        self.handle.update_settings(|s| s.effort = effort);
        self.remember();
        self.dirty = true;
    }

    /// Shift+Tab / bare `/effort`: the next of the current model's own levels.
    pub(super) fn cycle_effort(&mut self) {
        let next = view_models::next_effort(self.handle.settings().effort, &self.handle.model());
        self.set_effort(next);
    }

    /// Shift+Up / Shift+Down: nudge reasoning effort up or down one level.
    pub(super) fn step_effort(&mut self, delta: isize) {
        let current = self.handle.settings().effort;
        let next = view_models::step_effort(current, &self.handle.model(), delta);
        if next != current {
            self.set_effort(next);
        }
    }

    /// `/theme [auto|dark|light]`: switch color scheme, or toggle dark ↔ light when bare.
    pub(super) fn theme_command(&mut self, arg: &str) {
        use std::sync::atomic::Ordering;
        match arg.trim().to_ascii_lowercase().as_str() {
            mode @ ("" | "light" | "dark") => {
                let light = if mode.is_empty() { !crate::ui::theme::is_light() } else { mode == "light" };
                self.follow_os_theme.store(false, Ordering::Relaxed);
                crate::ui::theme::set_light(light);
                self.show_toast(if light { "Theme: light" } else { "Theme: dark" });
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

    /// Bare `/yolo` (credential fence) and `/fast` (priority tier) toggle; on/off set them.
    pub(super) fn toggle_command(&mut self, name: &str, arg: &str) {
        let enabled = match arg.to_ascii_lowercase().as_str() {
            "" if name == "/yolo" => !self.handle.yolo(),
            "" => !self.handle.settings().fast,
            "on" => true,
            "off" => false,
            _ => {
                self.note(format!("Unknown “{arg}” · {name}, {name} on or {name} off"), Tone::Muted);
                return;
            }
        };
        if name == "/yolo" {
            use chicken_core::models::ProviderKind;
            let provider = self.handle.provider();
            if provider == ProviderKind::Antigravity {
                self.note("↳ Gemini models always run without permission prompts", Tone::Muted);
                return;
            }
            self.handle.set_yolo(enabled);
            self.show_toast(match (provider, enabled) {
                (ProviderKind::Claude, true) => "YOLO mode on (no permission prompts)",
                (ProviderKind::Claude, false) => "YOLO mode off (Claude's permissions apply)",
                (_, true) => "YOLO mode on (credential fence off)",
                (_, false) => "YOLO mode off (credential fence on)",
            });
            return;
        }
        // Like effort, fast mode takes effect with the next request.
        self.handle.update_settings(|s| s.fast = enabled);
        let model = self.handle.model();
        if enabled && !model.fast {
            self.note(
                format!("↳ {} has no fast tier; requests go out at normal speed", model.display_name),
                Tone::Muted,
            );
        } else {
            self.show_toast(if enabled { "Fast mode on" } else { "Fast mode off" });
        }
    }

    /// Persist the thread's prompt stash to `<session_dir>/stash.json`.
    pub(super) fn persist_stash(&self) {
        if !self.persist {
            return;
        }
        let sid = self.handle.session_id();
        let _ = chicken_core::session::save_thread_stash(&self.home, &sid, &self.stash);
    }

    /// `Ctrl+S`: stash a typed draft, pop the top stash when empty, or cycle through remaining
    /// stashed prompts on repeated `Ctrl+S` while the restored draft is untouched.
    /// Stashes stay parked across turns, quits, and `/resume` until explicitly restored.
    pub(super) fn is_pasting(&self) -> bool {
        self.gallery.pasting(&self.pane_ref().composer.model)
    }

    pub(super) fn stash_or_pop(&mut self) {
        if self.is_pasting() {
            self.show_toast("Finishing image paste…");
            return;
        }
        let (is_empty, browse) = {
            let draft = &self.pane_ref().composer.model.draft.text;
            let matched = self.stash_browse.as_ref().is_some_and(|(saved, _)| saved == draft);
            (draft.trim().is_empty(), matched)
        };
        let browse = self.stash_browse.take().filter(|_| browse);
        if is_empty {
            if self.stash.is_empty() {
                self.show_toast("Nothing to stash");
            } else {
                self.click_stash();
            }
            return;
        }
        let current = self.take_draft_as_stash();
        let message = if let Some((_, remaining)) = browse {
            // Rotate restored prompts back to the bottom so the original order returns.
            if remaining > 0 && let Some(next) = self.stash.pop() {
                self.stash.insert(0, current);
                self.restore_stash(next, remaining - 1, "Restored oldest stash · Ctrl+S to re-stash");
                return;
            }
            self.stash.insert(0, current);
            "Returned to stash"
        } else {
            self.stash.push(current);
            "Stashed prompt"
        };
        self.persist_stash();
        let n = self.stash.len();
        self.show_toast(if n > 1 { format!("{message} ({n})") } else { "Stashed prompt".into() });
    }

    /// Clicking the `› Stashed:` line parks any draft at the bottom so clicks cycle indefinitely.
    pub(super) fn click_stash(&mut self) {
        if self.is_pasting() {
            self.show_toast("Finishing image paste…");
            return;
        }
        let Some(top) = self.stash.pop() else { return };
        if !self.pane().composer.model.draft.text.trim().is_empty() {
            let current = self.take_draft_as_stash();
            self.stash.insert(0, current);
        }
        self.restore_stash(top, self.stash.len(), "Restored stashed prompt");
    }

    pub(super) fn restore_stash(&mut self, entry: StashedPrompt, left: usize, last_message: &str) {
        self.restore_stashed_prompt(entry);
        self.stash_browse = Some((self.pane().composer.model.draft.text.clone(), left));
        self.persist_stash();
        self.show_toast(if left > 0 {
            format!("Restored stash ({left} more · Ctrl+S next)")
        } else {
            last_message.into()
        });
    }

    pub(super) fn take_draft_as_stash(&mut self) -> StashedPrompt {
        let composer = &mut self.pane().composer.model;
        let raw = composer.take();
        let mut media = Vec::new();
        for img in composer.images_in(&raw) {
            let path = if img.saved.is_file() { img.saved } else { img.src };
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

    pub(super) fn restore_stashed_prompt(&mut self, entry: StashedPrompt) {
        let mut text = entry.text;
        let composer = &mut match &self.active_agent {
            Some(id) => self.agent_panes.get_mut(id).unwrap_or(&mut self.main_pane),
            None => &mut self.main_pane,
        }
        .composer
        .model;
        composer.set("");
        for m in entry.media {
            let path = PathBuf::from(m.path);
            if !path.is_file() {
                continue;
            }
            let idx = match m.kind.as_str() {
                "image" => {
                    let mime = chicken_core::broker::image_mime_for_path(&path).unwrap_or("image/png");
                    self.gallery.request(&path, None);
                    composer.add_image(path.clone(), path, mime)
                }
                "audio" => composer.add_audio(path, m.duration_ms, m.bytes),
                _ => continue,
            };
            let marker = chicken_view::draft::chip_marker(idx)
                .map(|c| c.to_string())
                .unwrap_or_default();
            if let Some(i) = text.find(&m.label) {
                text.replace_range(i..i + m.label.len(), &marker);
            } else {
                if !text.is_empty() && !text.ends_with(' ') {
                    text.push(' ');
                }
                text.push_str(&marker);
            }
        }
        composer.set(&text);
    }

}
