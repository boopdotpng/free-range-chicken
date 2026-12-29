//! The `/` menu: while the draft is a bare `/word`, the matching commands with their arguments
//! and a line about each, directly above the composer. ↑↓ select, Tab completes, Enter
//! completes and runs (or, for a command with arguments not yet typed in full, completes so
//! they can follow), Esc hides it until the draft changes. Other keys go on to the composer.
use super::theme::{accent, dim, green, muted, rule};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome};
use chicken_view::commands::{Command, matching, parse};
use chicken_view::tuning::COMMAND_ROWS;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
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

    /// When the user has typed a known command followed by whitespace (and it takes arguments),
    /// keep showing its syntax row with live argument highlighting instead of vanishing.
    fn active_arg_command(&mut self) -> Option<(&'static Command, String)> {
        self.sync();
        if self.dismissed.is_some() || !matching(&self.draft).is_empty() {
            return None;
        }
        // Only for single-line slash commands with whitespace after the command name.
        if self.draft.contains('\n') {
            return None;
        }
        let trimmed_start = self.draft.trim_start();
        let rest = trimmed_start.strip_prefix('/')?;
        let (_, after_space) = rest.split_once(char::is_whitespace)?;
        let (cmd, _) = parse(&self.draft)?;
        cmd.takes_args().then(|| (cmd, after_space.to_owned()))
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

/// Highlight the active argument slot/option in `cmd.args` as the user types `raw_args`
/// (the slice immediately after the whitespace following `/name`).
fn highlight_args(cmd: &'static Command, raw_args: &str) -> Vec<Span<'static>> {
    let active = Style::new().fg(accent()).add_modifier(Modifier::BOLD);
    let ok = Style::new().fg(green()).add_modifier(Modifier::BOLD);
    let done = Style::new().fg(green());
    let idle = Style::new().fg(rule());
    let sep = Style::new().fg(dim());

    let trimmed = raw_args.trim_start();
    let trailing_space = !trimmed.is_empty()
        && raw_args
            .chars()
            .last()
            .is_some_and(char::is_whitespace);
    let mut parts = trimmed.split_whitespace();
    let first = parts.next();
    let has_second = parts.next().is_some();

    // 1. Pipe-separated literal choices with no internal spaces: `on|off`, `auto|dark|light`.
    if !cmd.args.contains(' ') && cmd.args.contains('|') {
        let mut out = Vec::new();
        let query = first.unwrap_or("").to_ascii_lowercase();
        for (i, choice) in cmd.args.split('|').enumerate() {
            if i > 0 {
                out.push(Span::styled("|", sep));
            }
            let style = if query.is_empty() {
                active
            } else if choice.eq_ignore_ascii_case(&query) {
                ok
            } else if choice.to_ascii_lowercase().starts_with(&query) {
                active
            } else {
                idle
            };
            out.push(Span::styled(choice.to_owned(), style));
        }
        return out;
    }

    // 2. Branching syntax with ` | ` (e.g. `/loop <time> <prompt> | stop`).
    if let Some((left, right)) = cmd.args.split_once(" | ") {
        let first_lower = first.unwrap_or("").to_ascii_lowercase();
        let right_lower = right.trim().to_ascii_lowercase();
        let typing_right = !first_lower.is_empty()
            && (right_lower.starts_with(&first_lower)
                || "cancel".starts_with(&first_lower)
                || "off".starts_with(&first_lower));
        let mut out = Vec::new();
        let slots: Vec<&str> = left.split_whitespace().collect();
        for (i, slot) in slots.iter().enumerate() {
            if i > 0 {
                out.push(Span::raw(" "));
            }
            let style = if typing_right {
                idle
            } else if i == 0 {
                match first {
                    None => active,
                    Some(tok) if trailing_space || has_second => {
                        if *slot == "<time>" && chicken_core::loops::parse_interval(tok).is_ok() {
                            done
                        } else {
                            muted().into()
                        }
                    }
                    Some(tok) => {
                        if *slot == "<time>" && chicken_core::loops::parse_interval(tok).is_ok() {
                            ok
                        } else {
                            active
                        }
                    }
                }
            } else if i == 1 && (trailing_space || has_second) {
                active
            } else {
                idle
            };
            out.push(Span::styled((*slot).to_owned(), style));
        }
        out.push(Span::styled(" | ", sep));
        let right_style = if typing_right {
            if first_lower == right_lower { ok } else { active }
        } else {
            idle
        };
        out.push(Span::styled(right.to_owned(), right_style));
        return out;
    }

    // 3. Simple positional argument(s) like `[N]`.
    let slots: Vec<&str> = cmd.args.split_whitespace().collect();
    let active_idx = match first {
        None => 0,
        Some(_) if trailing_space || has_second => 1.min(slots.len().saturating_sub(1)),
        Some(_) => 0,
    };
    let mut out = Vec::new();
    for (i, slot) in slots.iter().enumerate() {
        if i > 0 {
            out.push(Span::raw(" "));
        }
        let style = if i == active_idx { active } else { idle };
        out.push(Span::styled((*slot).to_owned(), style));
    }
    out
}

/// Optional Tab completion for literal keyword arguments (e.g. `/theme d` -> `/theme dark`,
/// `/loop s` -> `/loop stop`).
fn complete_arg(cmd: &'static Command, raw_args: &str) -> Option<String> {
    let trimmed = raw_args.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }
    let q = trimmed.to_ascii_lowercase();
    let candidates: Vec<&str> = if !cmd.args.contains(' ') && cmd.args.contains('|') {
        cmd.args.split('|').collect()
    } else if let Some((_, right)) = cmd.args.split_once(" | ") {
        vec![right.trim()]
    } else {
        Vec::new()
    };
    let matched = candidates
        .into_iter()
        .find(|c| c.to_ascii_lowercase().starts_with(&q) && !c.eq_ignore_ascii_case(&q))?;
    Some(format!("{} {matched}", cmd.name))
}

impl Component for CommandMenu {
    fn height(&mut self, _width: u16, _cx: &Cx) -> u16 {
        let n = self.shown().len().min(COMMAND_ROWS);
        if n > 0 {
            return n as u16 + 1;
        }
        if self.active_arg_command().is_some() {
            return 2;
        }
        0
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, _cx: &Cx) {
        self.hits.clear();
        let list = self.shown();
        if list.is_empty() {
            let Some((cmd, raw_args)) = self.active_arg_command() else {
                return;
            };
            if area.height < 2 {
                return;
            }
            let rule_fill = "─".repeat(area.width as usize);
            Span::styled(rule_fill, rule())
                .render(Rect::new(area.x, area.y, area.width, 1), canvas.buf);
            let margin = chicken_view::tuning::TRANSCRIPT_MARGIN;
            let width = area.width.saturating_sub(2 * margin);
            let mut spans = vec![
                Span::styled("› ", accent()),
                Span::styled(format!("{}  ", cmd.name), accent()),
            ];
            spans.extend(highlight_args(cmd, &raw_args));
            spans.push(Span::raw("  "));
            spans.push(Span::styled(cmd.about, dim()));
            Line::from(truncate(spans, width as usize)).render(
                Rect::new(area.x + margin, area.y + 1, width, 1),
                canvas.buf,
            );
            return;
        }
        if area.height < 2 {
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
        if list.is_empty() {
            if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
                return Outcome::Ignored;
            }
            if let Some((cmd, raw_args)) = self.active_arg_command() {
                match key.code {
                    KeyCode::Esc => {
                        self.dismissed = Some(self.draft.clone());
                        return Outcome::Handled;
                    }
                    KeyCode::Tab => {
                        if let Some(text) = complete_arg(cmd, &raw_args) {
                            return Outcome::Act(Action::CompleteCommand { text, run: false });
                        }
                    }
                    _ => {}
                }
            }
            return Outcome::Ignored;
        }
        if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
            return Outcome::Ignored;
        }
        let selected = self.selected.min(list.len() - 1);
        let cmd = list[selected];
        match key.code {
            KeyCode::Up if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.selected = selected.checked_sub(1).unwrap_or(list.len() - 1);
            }
            KeyCode::Down if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.selected = (selected + 1) % list.len();
            }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn highlights_active_argument_slots_as_user_types() {
        let loop_cmd = parse("/loop 5m").unwrap().0;
        // `/loop ` -> `<time>` highlighted in accent.
        let s0 = highlight_args(loop_cmd, "");
        assert_eq!(s0[0].content, "<time>");
        assert_eq!(s0[0].style.fg, Some(accent()));
        // `/loop 5m` -> `<time>` valid (green).
        let s1 = highlight_args(loop_cmd, "5m");
        assert_eq!(s1[0].style.fg, Some(green()));
        // `/loop 5m ` -> `<time>` green, `<prompt>` highlighted in accent.
        let s2 = highlight_args(loop_cmd, "5m ");
        assert_eq!(s2[0].style.fg, Some(green()));
        assert_eq!(s2[2].content, "<prompt>");
        assert_eq!(s2[2].style.fg, Some(accent()));
        // `/loop st` -> `stop` highlighted in accent and Tab completes it.
        let s3 = highlight_args(loop_cmd, "st");
        assert_eq!(s3.last().unwrap().content, "stop");
        assert_eq!(s3.last().unwrap().style.fg, Some(accent()));
        assert_eq!(complete_arg(loop_cmd, "st").as_deref(), Some("/loop stop"));

        // Choice commands highlight matching options and Tab-complete.
        let theme_cmd = parse("/theme d").unwrap().0;
        let st = highlight_args(theme_cmd, "d");
        let dark = st.iter().find(|s| s.content == "dark").unwrap();
        let light = st.iter().find(|s| s.content == "light").unwrap();
        assert_eq!(dark.style.fg, Some(accent()));
        assert_eq!(light.style.fg, Some(rule()));
        assert_eq!(complete_arg(theme_cmd, "d").as_deref(), Some("/theme dark"));
    }
}
