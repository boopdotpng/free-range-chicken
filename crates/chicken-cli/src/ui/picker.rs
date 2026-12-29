//! `chicken resume` and in-TUI `/resume`: search this directory's threads by opening prompt.
use super::theme::{accent, dim, ink, muted, paper, rule, straw};
use super::wrap::truncate;
use super::{Action, Canvas, Component, Cx, Outcome, Overlay};
use chicken_core::session::ThreadSummary;
use chicken_view::format::clean;
use crossterm::event::{Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Widget};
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

impl<'a> ThreadPicker<'a> {
    pub fn new(threads: &'a [ThreadSummary]) -> Self {
        Self {
            threads,
            query: String::new(),
            selected: 0,
        }
    }

    fn matches(&self) -> Vec<&'a ThreadSummary> {
        let needle = self.query.to_lowercase();
        self.threads
            .iter()
            .filter(|t| {
                needle.is_empty() || t.title.to_lowercase().contains(&needle) || t.id.contains(&needle)
            })
            .collect()
    }

    /// Draws the picker; returns where the cursor goes.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
        if area.width < 16 || area.height < 5 {
            return None;
        }
        let matches = self.matches();
        self.selected = self.selected.min(matches.len().saturating_sub(1));
        let row = |y| Rect::new(1, y, area.width - 2, 1);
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
        Some(((9 + self.query.width()).min(area.width as usize - 1) as u16, 1))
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
                KeyCode::Down => self.selected += 1,
                KeyCode::Backspace => {
                    self.query.pop();
                    self.selected = 0;
                }
                KeyCode::Char(c)
                    if !c.is_control() && !k.modifiers.contains(KeyModifiers::CONTROL) =>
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

    fn matches(&self) -> Vec<&ThreadSummary> {
        let needle = self.query.to_lowercase();
        self.threads
            .iter()
            .filter(|t| {
                needle.is_empty()
                    || t.title.to_lowercase().contains(&needle)
                    || t.id.contains(&needle)
            })
            .collect()
    }
}

impl Component for ResumeOverlay {
    fn render(&mut self, area: Rect, canvas: &mut Canvas, _cx: &Cx) {
        self.hits.clear();
        if area.width < 12 || area.height < 2 {
            return;
        }
        if area.width < 28 || area.height < 7 {
            let panel_h = 2u16.min(area.height);
            let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
            canvas.overlay_rect = Some(panel);
            Clear.render(panel, canvas.buf);
            Line::styled("Resume (widen)", accent())
                .render(Rect::new(panel.x + 1, panel.y, panel.width.saturating_sub(2), 1), canvas.buf);
            if panel_h > 1 {
                Line::styled("esc back", dim())
                    .render(Rect::new(panel.x + 1, panel.y + 1, panel.width.saturating_sub(2), 1), canvas.buf);
            }
            return;
        }
        let matches: Vec<usize> = {
            let needle = self.query.to_lowercase();
            self.threads
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    needle.is_empty()
                        || t.title.to_lowercase().contains(&needle)
                        || t.id.contains(&needle)
                })
                .map(|(i, _)| i)
                .collect()
        };
        self.selected = self.selected.min(matches.len().saturating_sub(1));
        let max_list = area.height.saturating_sub(6).min(10) as usize;
        let list_rows = matches.len().max(1).min(max_list);
        // top rule + search + blank + list + blank + hint
        let panel_h = (list_rows as u16 + 6).min(area.height);
        let panel = Rect::new(area.x, area.bottom() - panel_h, area.width, panel_h);
        canvas.overlay_rect = Some(panel);
        Clear.render(panel, canvas.buf);

        let row = |i: u16| Rect::new(panel.x + 2, panel.y + i, panel.width.saturating_sub(4), 1);
        let width = panel.width.saturating_sub(4) as usize;

        Span::styled("─".repeat(panel.width as usize), rule())
            .render(Rect::new(panel.x, panel.y, panel.width, 1), canvas.buf);
        Line::from(vec![
            Span::styled("─ ", rule()),
            Span::styled("Resume ", Style::new().fg(accent()).add_modifier(Modifier::BOLD)),
        ])
        .render(Rect::new(panel.x, panel.y, panel.width.saturating_sub(2), 1), canvas.buf);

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
            for (i, &ti) in matches.iter().skip(start).take(list_rows).enumerate() {
                let thread = &self.threads[ti];
                let active = start + i == self.selected;
                let is_cur = thread.id == self.current;
                let sy = panel.y + 3 + i as u16;
                self.hits.push((sy, start + i, thread.id.clone()));
                if active {
                    canvas
                        .buf
                        .set_style(Rect::new(panel.x, sy, panel.width, 1), Style::new().bg(paper()));
                }
                let spans = vec![
                    Span::styled(if active { "❯ " } else { "  " }, accent()),
                    Span::styled(if is_cur { "● " } else { "  " }, straw()),
                    Span::styled(format!("{:<8} ", age(thread)), dim()),
                    Span::styled(
                        clean(&thread.title),
                        if active {
                            Style::new().fg(ink()).add_modifier(Modifier::BOLD)
                        } else {
                            Style::new().fg(muted())
                        },
                    ),
                ];
                let mut line = Line::from(truncate(spans, width));
                if active {
                    line = line.style(Style::new().bg(paper()));
                }
                line.render(Rect::new(panel.x + 2, sy, width as u16, 1), canvas.buf);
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
            KeyCode::Down => self.selected += 1,
            KeyCode::Backspace => {
                self.query.pop();
                self.selected = 0;
            }
            KeyCode::Enter => {
                if let Some(thread) = self.matches().get(self.selected) {
                    if thread.id == self.current {
                        return Outcome::Act(Action::Back);
                    }
                    return Outcome::Act(Action::OpenThread(thread.id.clone()));
                }
            }
            KeyCode::Char(c) if !c.is_control() => {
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
        if let Some((_, idx, id)) = self.hits.iter().find(|(y, _, _)| *y == row).cloned() {
            if self.selected == idx {
                if id == self.current {
                    return Outcome::Act(Action::Back);
                }
                return Outcome::Act(Action::OpenThread(id));
            }
            self.selected = idx;
            return Outcome::Handled;
        }
        Outcome::Ignored
    }
}
