//! The `/` menu: while the draft is a bare `/word`, the matching commands with their arguments
//! and a line about each, directly above the composer. ↑↓ select, Tab completes, Enter
//! completes and runs (or, for a command with arguments not yet typed in full, completes so
//! they can follow), Esc hides it until the draft changes. Other keys go on to the composer.
use super::theme::{accent, dim, muted, rule};
use super::{Action, Canvas, Component, Cx, Outcome};
use chicken_view::commands::{Command, matching};
use chicken_view::tuning::COMMAND_ROWS;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

#[derive(Default)]
pub struct CommandMenu {
    /// The focused draft; set by the app before each frame and each key.
    pub draft: String,
    selected: usize,
    /// The draft the selection belongs to; a new query starts at the top.
    query: String,
    /// The draft Esc was pressed on; the menu stays hidden until it changes.
    dismissed: Option<String>,
}

impl CommandMenu {
    fn sync(&mut self) {
        if self.query != self.draft {
            self.query = self.draft.clone();
            self.selected = 0;
        }
        if self.dismissed.as_ref().is_some_and(|d| *d != self.draft) {
            self.dismissed = None;
        }
    }

    /// The commands shown now (empty when hidden).
    fn shown(&mut self) -> Vec<&'static Command> {
        self.sync();
        if self.dismissed.is_some() {
            return Vec::new();
        }
        matching(&self.draft)
    }
}

impl Component for CommandMenu {
    fn height(&mut self, _width: u16, _cx: &Cx) -> u16 {
        self.shown().len().min(COMMAND_ROWS) as u16
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, _cx: &Cx) {
        let list = self.shown();
        if list.is_empty() {
            return;
        }
        let selected = self.selected.min(list.len() - 1);
        let rows = (area.height as usize).min(COMMAND_ROWS);
        let first = (selected + 1).saturating_sub(rows);
        let name_w = list.iter().map(|c| c.name.len()).max().unwrap_or(0);
        let args_w = list.iter().map(|c| c.args.chars().count()).max().unwrap_or(0);
        let width = area.width.saturating_sub(2 * chicken_view::tuning::TRANSCRIPT_MARGIN);
        for (r, (i, c)) in list.iter().enumerate().skip(first).take(rows).enumerate() {
            let here = i == selected;
            let (marker, name) = if here { ("› ", accent()) } else { ("  ", muted()) };
            let line = Line::from(vec![
                Span::styled(marker, accent()),
                Span::styled(format!("{:<name_w$}  ", c.name), name),
                Span::styled(format!("{:<args_w$}  ", c.args), rule()),
                Span::styled(c.about, if here { muted() } else { dim() }),
            ]);
            line.render(Rect::new(area.x + chicken_view::tuning::TRANSCRIPT_MARGIN, area.y + r as u16, width, 1), canvas.buf);
        }
    }

    fn key(&mut self, key: &KeyEvent, _cx: &Cx) -> Outcome {
        let list = self.shown();
        if list.is_empty() || !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return Outcome::Ignored;
        }
        let selected = self.selected.min(list.len() - 1);
        let cmd = list[selected];
        match key.code {
            KeyCode::Up => self.selected = selected.checked_sub(1).unwrap_or(list.len() - 1),
            KeyCode::Down => self.selected = (selected + 1) % list.len(),
            KeyCode::Esc => self.dismissed = Some(self.draft.clone()),
            KeyCode::Tab => {
                let text = if cmd.takes_args() {
                    format!("{} ", cmd.name)
                } else {
                    cmd.name.to_owned()
                };
                return Outcome::Act(Action::CompleteCommand { text, run: false });
            }
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => {
                return Outcome::Ignored;
            }
            KeyCode::Enter => {
                // Arguments are optional, so a name typed in full runs as it is.
                let run = !cmd.takes_args() || cmd.runs_alone() || self.draft == cmd.name;
                let text = if run { cmd.name.to_owned() } else { format!("{} ", cmd.name) };
                return Outcome::Act(Action::CompleteCommand { text, run });
            }
            _ => return Outcome::Ignored,
        }
        Outcome::Handled
    }
}
