//! The input box: a rule, the word-wrapped draft with a hanging indent, and a rule. Editing
//! happens here; anything with effects outside the draft becomes an `Action`. The bottom rule
//! is left for the footer to label.
use super::theme::{chip, chip_selected, dim, failed, muted, rule, shell};
use super::{Action, Canvas, Component, Cx, Outcome};
use crate::images::Gallery;
use chicken_view::draft::{Chip, Composer, chip_index, sanitize};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_segmentation::UnicodeSegmentation;

#[derive(Default)]
pub struct ComposerView {
    pub model: Composer,
    /// Shown on the top rule, e.g. which subagent this composer steers.
    pub title: Option<String>,
    /// True after typing `!` as the first character on an idle main composer.
    pub shell_mode: bool,
    /// Content width at the last render, for Up/Down between wrapped rows.
    width: usize,
    /// A voice note being recorded; set by the app before each frame. Shown on the top rule.
    pub recording: Option<RecordingView>,
    /// Submitted raw drafts in this session, oldest first, for Up/Down history recall.
    history: Vec<String>,
    history_idx: Option<usize>,
    history_saved: String,
    /// Enter during a clipboard read applies only to this exact draft.
    pending_submit: Option<(String, bool)>,
}

/// What the top rule shows while recording.
#[derive(Clone, Debug, Default)]
pub struct RecordingView {
    pub elapsed_ms: u64,
    /// Recent levels as meter glyphs, oldest first.
    pub meter: String,
    pub capped: bool,
}

impl RecordingView {
    fn spans(&self) -> Vec<Span<'static>> {
        let clock = chicken_view::draft::clock(self.elapsed_ms);
        let mut spans = vec![
            Span::styled("─ ", rule()),
            Span::styled("● REC ", Style::new().fg(failed())),
            Span::raw(format!("{clock} ")),
            Span::styled(self.meter.clone(), Style::new().fg(chip())),
        ];
        let hint = if self.capped {
            " · max length reached · Enter to attach · Esc cancel "
        } else {
            " · Enter or Ctrl+R to attach · Esc cancel "
        };
        spans.push(Span::styled(hint, dim()));
        spans
    }
}

impl ComposerView {
    pub(crate) fn submit(&mut self, gallery: &Gallery, later: bool) -> Option<Action> {
        if gallery.pasting(&self.model) {
            self.pending_submit = Some((self.model.draft.text.clone(), later));
            return None;
        }
        let raw = self.model.take();
        self.record_history(&raw);
        Some(Action::Submit { raw, later })
    }

    pub fn resume_submit(&mut self, gallery: &Gallery) -> Option<Action> {
        let (raw, later) = self.pending_submit.take()?;
        if raw != self.model.draft.text {
            return None;
        }
        self.submit(gallery, later)
    }

    fn content_width(width: u16) -> usize {
        (width as usize).saturating_sub(3).max(1)
    }

    /// Remember a submitted prompt for Up/Down recall (deduping consecutive repeats).
    pub fn record_history(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.history.last().map(String::as_str) != Some(trimmed) {
            self.history.push(raw.to_owned());
        }
        self.history_idx = None;
        self.history_saved.clear();
    }

    fn history_prev(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let next = match self.history_idx {
            None => {
                if !self.model.draft.text.is_empty() {
                    return false;
                }
                self.history_saved = self.model.draft.text.clone();
                self.history.len() - 1
            }
            Some(0) => return true,
            Some(i) => i - 1,
        };
        self.history_idx = Some(next);
        let entry = self.history[next].clone();
        if let Some(cmd) = entry.strip_prefix('!') {
            self.shell_mode = true;
            self.model.set(cmd);
        } else {
            self.shell_mode = false;
            self.model.set(&entry);
        }
        true
    }

    fn history_next(&mut self) -> bool {
        let Some(i) = self.history_idx else {
            return false;
        };
        if i + 1 < self.history.len() {
            let next = i + 1;
            self.history_idx = Some(next);
            let entry = self.history[next].clone();
            if let Some(cmd) = entry.strip_prefix('!') {
                self.shell_mode = true;
                self.model.set(cmd);
            } else {
                self.shell_mode = false;
                self.model.set(&entry);
            }
        } else {
            self.history_idx = None;
            let saved = std::mem::take(&mut self.history_saved);
            self.shell_mode = false;
            self.model.set(&saved);
        }
        true
    }

    /// Move the cursor one wrapped row up or down. False at the first or last row.
    fn vertical(&mut self, down: bool) -> bool {
        let chips = &self.model.chips;
        let draft = &mut self.model.draft;
        let rows = draft.rows(self.width.max(1), chips).to_vec();
        let (row, col) = draft.cursor_pos(chips);
        let target = if down { row + 1 } else { row.wrapping_sub(1) };
        if target >= rows.len() {
            return false;
        }
        let text = draft.row_text(target);
        let mut offset = rows[target];
        let mut cols = 0;
        for g in text.graphemes(true) {
            let w = match chip_index(g) {
                Some(i) => chips.get(i).map_or(1, |c| unicode_width::UnicodeWidthStr::width(c.label().as_str())),
                None => unicode_width::UnicodeWidthStr::width(g),
            };
            if cols + w > col {
                break;
            }
            cols += w;
            offset += g.len();
        }
        draft.cursor = offset;
        true
    }
}

impl Component for ComposerView {
    fn height(&mut self, width: u16, cx: &Cx) -> u16 {
        let rows = self
            .model
            .draft
            .rows(Self::content_width(width), &self.model.chips)
            .len();
        let max = (cx.screen_height as usize / 3).max(1);
        // Top rule, draft rows, bottom rule. Status/jobs/effort live on the 1 row beneath.
        rows.min(max) as u16 + 2
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, _cx: &Cx) {
        if area.height < 3 {
            return;
        }
        let width = area.width as usize;
        let content = Self::content_width(area.width);
        self.width = content;
        let chips = &self.model.chips;
        let draft = &mut self.model.draft;
        let total = draft.rows(content, chips).len();
        let (crow, ccol) = draft.cursor_pos(chips);
        let n = (area.height as usize - 2).min(total).max(1);
        let start = crow.saturating_sub(n - 1).min(total - n);
        let rule_color = if self.shell_mode { shell() } else { rule() };
        let rule = Span::styled("─".repeat(width), rule_color);
        rule.clone()
            .render(Rect::new(area.x, area.y, area.width, 1), canvas.buf);
        rule.render(
            Rect::new(area.x, area.y + area.height - 1, area.width, 1),
            canvas.buf,
        );
        if let Some(rec) = &self.recording {
            Line::from(rec.spans()).render(
                Rect::new(area.x, area.y, area.width.saturating_sub(2), 1),
                canvas.buf,
            );
        } else if let Some(title) = &self.title {
            let label = format!("─ {title} ");
            Span::styled(label, muted()).render(
                Rect::new(area.x, area.y, area.width.saturating_sub(2), 1),
                canvas.buf,
            );
        }
        let near = draft.chip_near_cursor();
        for r in 0..n {
            let i = start + r;
            let prompt = if i == 0 {
                if self.shell_mode {
                    Span::styled("! ", shell())
                } else {
                    Span::styled("❯ ", muted())
                }
            } else {
                Span::styled("  ", muted())
            };
            let mut spans = vec![prompt];
            if self.shell_mode && draft.text.is_empty() && i == 0 {
                spans.push(Span::styled("run a shell command", dim()));
            } else {
                let mut run = String::new();
                for g in draft.row_text(i).graphemes(true) {
                    match chip_index(g).and_then(|c| chips.get(c).map(|chip| (c, chip))) {
                        Some((c, ch)) => {
                            spans.push(Span::raw(std::mem::take(&mut run)));
                            let style = Style::new().fg(chip());
                            let style = if near == Some(c) {
                                style.bg(chip_selected())
                            } else {
                                style
                            };
                            spans.push(Span::styled(ch.label(), style));
                        }
                        None => run.push_str(g),
                    }
                }
                spans.push(Span::raw(run));
            }
            Line::from(spans).render(
                Rect::new(area.x, area.y + 1 + r as u16, area.width, 1),
                canvas.buf,
            );
        }
        let x = (2 + ccol).min(width.saturating_sub(1)) as u16;
        canvas.cursor = Some((area.x + x, area.y + 1 + (crow - start) as u16));
    }

    fn key(&mut self, key: &KeyEvent, cx: &Cx) -> Outcome {
        self.pending_submit = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let super_ = key.modifiers.contains(KeyModifiers::SUPER);
        match key.code {
            KeyCode::Up if !ctrl && !alt && !shift && !super_ => {
                if !self.vertical(false) {
                    if !cx.session.queue.items.is_empty() {
                        return Outcome::Act(Action::RestoreSteers);
                    }
                    if self.history_prev() {
                        return Outcome::Handled;
                    }
                    return Outcome::Act(Action::RestoreSteers);
                }
                return Outcome::Handled;
            }
            KeyCode::Down if !ctrl && !alt && !shift && !super_ => {
                if !self.vertical(true) && !self.history_next() {
                    if !cx.root.jobs.is_empty() {
                        return Outcome::Act(Action::FocusJobs);
                    }
                    if !cx.root.all_agents().is_empty() {
                        return Outcome::Act(Action::FocusDock);
                    }
                }
                return Outcome::Handled;
            }
            _ => {}
        }
        let mut edited = false;
        let draft = &mut self.model.draft;
        match key.code {
            KeyCode::Char('o') if ctrl => {
                let near = draft
                    .chip_near_cursor()
                    .and_then(|i| self.model.chips.get(i));
                if let Some(Chip::Audio(a)) = near {
                    return Outcome::Act(Action::PlayAudio(a.path.clone()));
                }
                let n = near.and_then(|chip| match chip {
                    Chip::Image(img) => Some(img.n),
                    _ => None,
                });
                return Outcome::Act(match n {
                    Some(n) => Action::ExpandImage(Some(n)),
                    None => Action::ToggleDetails,
                });
            }
            KeyCode::Char('v') if ctrl => return Outcome::Act(Action::PasteImage),
            KeyCode::Char('r') if ctrl => return Outcome::Act(Action::ToggleRecording),
            KeyCode::Char('g') if ctrl => return Outcome::Act(Action::EditDraft),
            KeyCode::Char('s') if ctrl => return Outcome::Act(Action::StashOrPop),
            // Ctrl/Alt/Cmd+Down: back to the bottom of the transcript (the app's).
            KeyCode::Down if ctrl || alt || key.modifiers.contains(KeyModifiers::SUPER) => {
                return Outcome::Ignored;
            }
            KeyCode::Esc if self.shell_mode => {
                self.shell_mode = false;
                *draft = Default::default();
                return Outcome::Handled;
            }
            KeyCode::Char('u') if ctrl => {
                if draft.text.is_empty() && self.shell_mode {
                    self.shell_mode = false;
                }
                *draft = Default::default();
                edited = true;
            }
            KeyCode::Char('a') if ctrl => draft.cursor = 0,
            KeyCode::Char('e') if ctrl => draft.cursor = draft.text.len(),
            KeyCode::Home => draft.cursor = 0,
            KeyCode::End => draft.cursor = draft.text.len(),
            // Words: Option+arrows arrive as Alt+arrows or (readline) Alt+B/F; Option+Backspace
            // as ESC DEL (Alt+Backspace) with Option-as-Meta, and some terminals send Ctrl+W or
            // Ctrl+H/Ctrl+Backspace instead.
            KeyCode::Left if alt || ctrl => draft.cursor = draft.word_left(),
            KeyCode::Right if alt || ctrl => draft.cursor = draft.word_right(),
            KeyCode::Char('b') if alt => draft.cursor = draft.word_left(),
            KeyCode::Char('f') if alt => draft.cursor = draft.word_right(),
            KeyCode::Backspace if alt || ctrl => {
                draft.delete_word_back();
                edited = true;
            }
            KeyCode::Char('w' | 'h') if ctrl => {
                draft.delete_word_back();
                edited = true;
            }
            KeyCode::Delete if alt => {
                draft.delete_word_forward();
                edited = true;
            }
            KeyCode::Char('d') if alt => {
                draft.delete_word_forward();
                edited = true;
            }
            KeyCode::Left => draft.cursor = draft.left(),
            KeyCode::Right => draft.cursor = draft.right(),
            KeyCode::Backspace => {
                if draft.text.is_empty() && self.shell_mode {
                    self.shell_mode = false;
                } else {
                    draft.backspace();
                }
                edited = true;
            }
            KeyCode::Delete => {
                draft.delete();
                edited = true;
            }
            KeyCode::Char('j') if ctrl => {
                draft.insert("\n");
                edited = true;
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                draft.insert("\n");
                edited = true;
            }
            KeyCode::Enter if self.shell_mode && !draft.text.trim().is_empty() => {
                self.shell_mode = false;
                let cmd = self.model.take();
                self.record_history(&format!("!{cmd}"));
                return Outcome::Act(Action::RunShell(cmd));
            }
            KeyCode::Enter if !self.shell_mode && !draft.text.trim().is_empty() => {
                return self.submit(cx.gallery, alt).map_or(Outcome::Handled, Outcome::Act);
            }
            KeyCode::Enter => {}
            KeyCode::Char('!')
                if !self.shell_mode
                    && !ctrl
                    && !alt
                    && draft.text.is_empty()
                    && cx.agent.is_none()
                    && !cx.session.is_running() =>
            {
                self.shell_mode = true;
                edited = true;
            }
            KeyCode::Char(c) if !ctrl && !alt && !c.is_control() => {
                draft.insert(&sanitize(&c.to_string()));
                edited = true;
            }
            _ => return Outcome::Ignored,
        }
        if edited {
            self.history_idx = None;
        }
        Outcome::Handled
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chicken_view::Session;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn bang_toggles_shell_mode_and_submits_run_shell() {
        let session = Session::new();
        crate::ui::with_test_cx(&session, |cx| {
            let mut c = ComposerView::default();
            // Typing `!` on empty draft enters shell mode without inserting `!`.
            assert_eq!(c.key(&key(KeyCode::Char('!')), cx), Outcome::Handled);
            assert!(c.shell_mode);
            assert!(c.model.draft.text.is_empty());

            // Backspace on empty shell mode exits cleanly.
            assert_eq!(c.key(&key(KeyCode::Backspace), cx), Outcome::Handled);
            assert!(!c.shell_mode);

            // Typing `!` after other text inserts a literal `!`.
            c.key(&key(KeyCode::Char('h')), cx);
            c.key(&key(KeyCode::Char('!')), cx);
            assert!(!c.shell_mode);
            assert_eq!(c.model.draft.text, "h!");

            // Clear, enter shell mode, type command, press Enter -> Action::RunShell.
            c.model.set("");
            c.key(&key(KeyCode::Char('!')), cx);
            assert!(c.shell_mode);
            for ch in "git status".chars() {
                c.key(&key(KeyCode::Char(ch)), cx);
            }
            assert_eq!(
                c.key(&key(KeyCode::Enter), cx),
                Outcome::Act(Action::RunShell("git status".into()))
            );
            assert!(!c.shell_mode);
            assert!(c.model.draft.text.is_empty());

            // Esc exits shell mode and clears the draft.
            c.key(&key(KeyCode::Char('!')), cx);
            c.key(&key(KeyCode::Char('x')), cx);
            assert_eq!(c.key(&key(KeyCode::Esc), cx), Outcome::Handled);
            assert!(!c.shell_mode);
            assert!(c.model.draft.text.is_empty());
        });
    }
}
