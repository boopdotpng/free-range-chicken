//! The input box: a rule, the word-wrapped draft with a hanging indent, and a rule. Editing
//! happens here; anything with effects outside the draft becomes an `Action`. The bottom rule
//! is left for the footer to label.
use super::theme::{CHIP, CHIP_SELECTED, DIM, FAILED, MUTED, RULE};
use super::{Action, Canvas, Component, Cx, Outcome};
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
    /// Content width at the last render, for Up/Down between wrapped rows.
    width: usize,
    /// A voice note being recorded; set by the app before each frame. Shown on the top rule.
    pub recording: Option<RecordingView>,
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
            Span::styled("─ ", RULE),
            Span::styled("● REC ", Style::new().fg(FAILED)),
            Span::raw(format!("{clock} ")),
            Span::styled(self.meter.clone(), Style::new().fg(CHIP)),
        ];
        let hint = if self.capped {
            " · max length reached · Enter to attach · Esc cancel "
        } else {
            " · Enter or Ctrl+R to attach · Esc cancel "
        };
        spans.push(Span::styled(hint, DIM));
        spans
    }
}

impl ComposerView {
    fn content_width(width: u16) -> usize {
        (width as usize).saturating_sub(3).max(1)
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
        // Top rule, draft rows, bottom rule, plus 1 breathing row below so the bottom rule clears
        // rounded macOS terminal corners cleanly.
        rows.min(max) as u16 + 3
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, _cx: &Cx) {
        if area.height < 3 {
            return;
        }
        let bottom_pad = u16::from(area.height >= 4);
        let width = area.width as usize;
        let content = Self::content_width(area.width);
        self.width = content;
        let chips = &self.model.chips;
        let draft = &mut self.model.draft;
        let total = draft.rows(content, chips).len();
        let (crow, ccol) = draft.cursor_pos(chips);
        let n = (area.height as usize - 2 - bottom_pad as usize).min(total).max(1);
        let start = crow.saturating_sub(n - 1).min(total - n);
        let rule = Span::styled("─".repeat(width), RULE);
        rule.clone()
            .render(Rect::new(area.x, area.y, area.width, 1), canvas.buf);
        rule.render(
            Rect::new(area.x, area.y + area.height - 1 - bottom_pad, area.width, 1),
            canvas.buf,
        );
        if let Some(rec) = &self.recording {
            Line::from(rec.spans()).render(
                Rect::new(area.x, area.y, area.width.saturating_sub(2), 1),
                canvas.buf,
            );
        } else if let Some(title) = &self.title {
            let label = format!("─ {title} ");
            Span::styled(label, MUTED).render(
                Rect::new(area.x, area.y, area.width.saturating_sub(2), 1),
                canvas.buf,
            );
        }
        let near = draft.chip_near_cursor();
        for r in 0..n {
            let i = start + r;
            let mut spans = vec![Span::styled(if i == 0 { "❯ " } else { "  " }, MUTED)];
            let mut run = String::new();
            for g in draft.row_text(i).graphemes(true) {
                match chip_index(g).and_then(|c| chips.get(c).map(|chip| (c, chip))) {
                    Some((c, chip)) => {
                        spans.push(Span::raw(std::mem::take(&mut run)));
                        let style = Style::new().fg(CHIP);
                        let style = if near == Some(c) {
                            style.bg(CHIP_SELECTED)
                        } else {
                            style
                        };
                        spans.push(Span::styled(chip.label(), style));
                    }
                    None => run.push_str(g),
                }
            }
            spans.push(Span::raw(run));
            Line::from(spans).render(
                Rect::new(area.x, area.y + 1 + r as u16, area.width, 1),
                canvas.buf,
            );
        }
        let x = (2 + ccol).min(width.saturating_sub(1)) as u16;
        canvas.cursor = Some((area.x + x, area.y + 1 + (crow - start) as u16));
    }

    fn key(&mut self, key: &KeyEvent, _cx: &Cx) -> Outcome {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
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
            // Ctrl/Alt/Cmd+Down: back to the bottom of the transcript (the app's).
            KeyCode::Down if ctrl || alt || key.modifiers.contains(KeyModifiers::SUPER) => {
                return Outcome::Ignored;
            }
            KeyCode::Up => {
                if !self.vertical(false) {
                    return Outcome::Act(Action::RestoreSteers);
                }
            }
            KeyCode::Down => {
                self.vertical(true);
            }
            KeyCode::Char('u') if ctrl => *draft = Default::default(),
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
            KeyCode::Backspace if alt || ctrl => draft.delete_word_back(),
            KeyCode::Char('w' | 'h') if ctrl => draft.delete_word_back(),
            KeyCode::Delete if alt => draft.delete_word_forward(),
            KeyCode::Char('d') if alt => draft.delete_word_forward(),
            KeyCode::Left => draft.cursor = draft.left(),
            KeyCode::Right => draft.cursor = draft.right(),
            KeyCode::Backspace => draft.backspace(),
            KeyCode::Delete => draft.delete(),
            KeyCode::Char('j') if ctrl => draft.insert("\n"),
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => draft.insert("\n"),
            KeyCode::Enter if !draft.text.trim().is_empty() => {
                let raw = self.model.take();
                return Outcome::Act(Action::Submit { raw, later: alt });
            }
            KeyCode::Enter => {}
            KeyCode::Char(c) if !ctrl && !alt && !c.is_control() => {
                draft.insert(&sanitize(&c.to_string()))
            }
            _ => return Outcome::Ignored,
        }
        Outcome::Handled
    }
}
