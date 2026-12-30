//! `chicken resume` and in-TUI `/resume`: search this directory's threads by opening prompt.
use super::theme::{accent, dim, ink, muted, straw};
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use chicken_core::session::ThreadSummary;
use chicken_view::format::clean;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;
use unicode_width::UnicodeWidthStr;

pub struct ThreadPicker<'a> {
    threads: &'a [ThreadSummary],
    pub query: String,
    selected: usize,
}

/// What a key did to the picker.
pub enum Picked {
    Pending,
    Cancel,
    Thread(String),
}

fn age(thread: &ThreadSummary) -> String {
    match thread.modified.elapsed().unwrap_or_default().as_secs() {
        0..60 => "now".into(),
        s @ 60..3600 => format!("{}m ago", s / 60),
        s @ 3600..86400 => format!("{}h ago", s / 3600),
        s => format!("{}d ago", s / 86400),
    }
}

fn matching<'a>(threads: &'a [ThreadSummary], query: &str) -> impl Iterator<Item = &'a ThreadSummary> {
    let needle = query.to_lowercase();
    threads.iter().filter(move |t| {
        needle.is_empty() || t.title.to_lowercase().contains(&needle) || t.id.contains(&needle)
    })
}

impl<'a> ThreadPicker<'a> {
    pub fn new(threads: &'a [ThreadSummary]) -> Self {
        Self {
            threads,
            query: String::new(),
            selected: 0,
        }
    }

    fn matches(&self) -> Vec<&'a ThreadSummary> {
        matching(self.threads, &self.query).collect()
    }

    /// Draws the picker; returns where the cursor goes.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
        if area.width < 16 || area.height < 5 {
            return None;
        }
        let matches = self.matches();
        self.selected = self.selected.min(matches.len().saturating_sub(1));
        let row = |y| Rect::new(area.x + 1, area.y + y, area.width - 2, 1);
        let height = area.height as usize - 4;
        let start = self
            .selected
            .saturating_sub(height / 2)
            .min(matches.len().saturating_sub(height));
        Span::styled("Resume a thread", accent()).bold().render(row(0), buf);
        Line::from(vec![Span::styled("Search  ", muted()), Span::raw(self.query.clone())])
            .render(row(1), buf);
        if matches.is_empty() {
            Span::styled("No matching threads", muted()).render(row(3), buf);
        }
        for (i, thread) in matches.iter().skip(start).take(height).enumerate() {
            let active = start + i == self.selected;
            Line::from(vec![
                Span::styled(if active { "❯ " } else { "  " }, accent()),
                Span::styled(format!("{:<10}", age(thread)), muted()),
                Span::styled(
                    clean(&thread.title),
                    if active { accent() } else { Color::Reset },
                ),
            ])
            .render(row(i as u16 + 3), buf);
        }
        Some((
            area.x + (9 + self.query.width()).min(area.width as usize - 1) as u16,
            area.y + 1,
        ))
    }

    pub fn input(&mut self, event: Event) -> Picked {
        match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
                KeyCode::Esc => return Picked::Cancel,
                KeyCode::Char('c' | 'd') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                    return Picked::Cancel;
                }
                KeyCode::Enter => {
                    if let Some(thread) = self.matches().get(self.selected) {
                        return Picked::Thread(thread.id.clone());
                    }
                }
                KeyCode::Up => self.selected = self.selected.saturating_sub(1),
                KeyCode::Down => {
                    let max = matching(self.threads, &self.query).count().saturating_sub(1);
                    self.selected = (self.selected + 1).min(max);
                }
                KeyCode::Backspace => {
                    self.query.pop();
                    self.selected = 0;
                }
                KeyCode::Char(c)
                    if !c.is_control()
                        && !k
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
                {
                    self.query.push(c);
                    self.selected = 0;
                }
                _ => {}
            },
            Event::Paste(s) => {
                self.query.push_str(&clean(s.trim()).replace('\n', " "));
                self.selected = 0;
            }
            _ => {}
        }
        Picked::Pending
    }
}

/// Run the picker fullscreen. `None`: cancelled.
pub async fn pick_thread(threads: &[ThreadSummary]) -> anyhow::Result<Option<String>> {
    use futures_util::StreamExt;
    let mut term = ratatui::try_init()?;
    let _restore = crate::term::Restore;
    let mut keys = crossterm::event::EventStream::new();
    let mut picker = ThreadPicker::new(threads);
    loop {
        term.draw(|f| {
            let area = f.area();
            if let Some(cursor) = picker.render(area, f.buffer_mut()) {
                f.set_cursor_position(cursor);
            }
        })?;
        let Some(event) = keys.next().await else {
            return Ok(None);
        };
        match picker.input(event?) {
            Picked::Pending => {}
            Picked::Cancel => return Ok(None),
            Picked::Thread(id) => return Ok(Some(id)),
        }
    }
}

/// Compact bottom-anchored `/resume` overlay inside the TUI, matching `/model`, `/stats`, and
/// `The flock`.
pub struct ResumeOverlay {
    threads: Vec<ThreadSummary>,
    current: String,
    query: String,
    selected: usize,
    /// Clickable rows: `(screen_row, match_index, thread_id)`.
    hits: Vec<(u16, usize, String)>,
}

impl ResumeOverlay {
    pub fn new(threads: Vec<ThreadSummary>, current: String) -> Self {
        Self {
            threads,
            current,
            query: String::new(),
            selected: 0,
            hits: Vec::new(),
        }
    }

    fn open(&self, id: &str) -> Outcome {
        Outcome::Act(if id == self.current {
            Action::Back
        } else {
            Action::OpenThread(id.to_owned())
        })
    }
}

impl Component for ResumeOverlay {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, _cx: &Cx) {
        self.hits.clear();
        if !canvas.panel_fits(area, 28, 7, "Resume (widen)") {
            return;
        }
        let matches: Vec<_> = matching(&self.threads, &self.query).collect();
        self.selected = self.selected.min(matches.len().saturating_sub(1));
        let max_list = area.height.saturating_sub(6).min(10) as usize;
        let list_rows = matches.len().max(1).min(max_list);
        // top rule + search + blank + list + blank + hint
        let panel = canvas.panel(area, list_rows as u16 + 6, "Resume ", "");
        let row = super::panel::rows(panel);

        // Search line.
        Line::from(vec![
            Span::styled("Search  ", dim()),
            Span::styled(self.query.clone(), ink()),
        ])
        .render(row(1), canvas.buf);
        let cx_pos = (panel.x + 2 + 8 + self.query.width() as u16).min(panel.right().saturating_sub(2));
        canvas.cursor = Some((cx_pos, panel.y + 1));

        if matches.is_empty() {
            Span::styled("  No matching threads", muted()).render(row(3), canvas.buf);
        } else {
            let start = self
                .selected
                .saturating_sub(list_rows.saturating_sub(1))
                .min(matches.len().saturating_sub(list_rows));
            for (i, thread) in matches.iter().skip(start).take(list_rows).enumerate() {
                let active = start + i == self.selected;
                let is_cur = thread.id == self.current;
                let sy = panel.y + 3 + i as u16;
                self.hits.push((sy, start + i, thread.id.clone()));
                let spans = vec![
                    Span::styled(if active { "❯ " } else { "  " }, accent()),
                    Span::styled(if is_cur { "● " } else { "  " }, straw()),
                    Span::styled(format!("{:<8} ", age(thread)), dim()),
                    Span::styled(
                        clean(&thread.title),
                        super::panel::choice_style(active),
                    ),
                ];
                canvas.choice(panel, sy, active, spans);
            }
        }

        Line::styled("type to filter · ↑↓ select · ↵ resume · esc cancel", dim())
            .render(row(panel.height.saturating_sub(1)), canvas.buf);
    }

    fn key(&mut self, key: &KeyEvent, _cx: &Cx) -> Outcome {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return Outcome::Ignored;
        }
        match key.code {
            KeyCode::Esc => return Outcome::Act(Action::Back),
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                let max = matching(&self.threads, &self.query).count().saturating_sub(1);
                self.selected = (self.selected + 1).min(max);
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.selected = 0;
            }
            KeyCode::Enter => {
                if let Some(thread) = matching(&self.threads, &self.query).nth(self.selected) {
                    return self.open(&thread.id);
                }
            }
            KeyCode::Char(c)
                if !c.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::SUPER) =>
            {
                self.query.push(c);
                self.selected = 0;
            }
            _ => {}
        }
        Outcome::Handled
    }
}

impl Overlay for ResumeOverlay {
    fn click(&mut self, _col: u16, row: u16) -> Outcome {
        if let Some((_, idx, id)) = self.hits.iter().find(|(y, _, _)| *y == row) {
            if self.selected == *idx {
                return self.open(id);
            }
            self.selected = *idx;
            return Outcome::Handled;
        }
        Outcome::Ignored
    }
}
