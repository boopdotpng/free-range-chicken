//! The `/` menu: while the draft is a bare `/word`, the matching commands with their arguments
//! and a line about each, directly above the composer. ↑↓ select, Tab completes, Enter
//! completes and runs (or, for a command with arguments not yet typed in full, completes so
//! they can follow), Esc hides it until the draft changes. Other keys go on to the composer.
use super::theme::{accent, dim, muted, rule};
use super::wrap::truncate;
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
    /// Screen row -> command drawn last frame, for mouse clicks.
    hits: Vec<(u16, &'static Command)>,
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

    /// Clicking a command row in the menu completes or runs it.
    pub fn click(&mut self, row: u16) -> Outcome {
        let Some(&(_, cmd)) = self.hits.iter().find(|(y, _)| *y == row) else {
            return Outcome::Ignored;
        };
        let run = !cmd.takes_args() || cmd.runs_alone() || self.draft == cmd.name;
        let text = if run {
            cmd.name.to_owned()
        } else {
            format!("{} ", cmd.name)
        };
        Outcome::Act(Action::CompleteCommand { text, run })
    }
}

impl Component for CommandMenu {
    fn height(&mut self, _width: u16, _cx: &Cx) -> u16 {
        let n = self.shown().len().min(COMMAND_ROWS);
        if n == 0 { 0 } else { n as u16 + 1 }
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, _cx: &Cx) {
        self.hits.clear();
        let list = self.shown();
        if list.is_empty() || area.height < 2 {
            return;
        }
        let selected = self.selected.min(list.len() - 1);
        let rows = (area.height as usize - 1).min(COMMAND_ROWS);
        let first = (selected + 1).saturating_sub(rows);
        let visible: Vec<(usize, &'static Command)> =
            list.iter().copied().enumerate().skip(first).take(rows).collect();

        // Top separator rule with a quiet scroll count when more commands sit off-screen.
        let rule_fill = "─".repeat(area.width as usize);
        Span::styled(rule_fill, rule())
            .render(Rect::new(area.x, area.y, area.width, 1), canvas.buf);
        if list.len() > rows {
            let tag = format!(" {}-{} of {} ", first + 1, first + visible.len(), list.len());
            let w = tag.len() as u16;
            if area.width > w + 2 {
                Span::styled(tag, dim()).render(
                    Rect::new(area.x + area.width - w - 1, area.y, w, 1),
                    canvas.buf,
                );
            }
        }

        let name_w = visible.iter().map(|(_, c)| c.name.len()).max().unwrap_or(0);
        let args_w = visible
            .iter()
            .map(|(_, c)| c.args.chars().count())
            .max()
            .unwrap_or(0);
        let margin = chicken_view::tuning::TRANSCRIPT_MARGIN;
        let width = area.width.saturating_sub(2 * margin);
        for (r, (i, c)) in visible.into_iter().enumerate() {
            let sy = area.y + 1 + r as u16;
            self.hits.push((sy, c));
            let here = i == selected;
            let (marker, name) = if here { ("› ", accent()) } else { ("  ", muted()) };
            let mut spans = vec![
                Span::styled(marker, accent()),
                Span::styled(format!("{:<name_w$}  ", c.name), name),
            ];
            if args_w > 0 {
                spans.push(Span::styled(format!("{:<args_w$}  ", c.args), rule()));
            }
            spans.push(Span::styled(c.about, if here { muted() } else { dim() }));
            Line::from(truncate(spans, width as usize)).render(
                Rect::new(area.x + margin, sy, width, 1),
                canvas.buf,
            );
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
