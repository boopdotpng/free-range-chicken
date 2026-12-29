//! `chicken resume`: search this directory's threads by opening prompt.
use super::theme::{ACCENT, MUTED};
use chicken_core::session::ThreadSummary;
use chicken_view::format::clean;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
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
        Span::styled("Resume a thread", ACCENT).bold().render(row(0), buf);
        Line::from(vec![Span::styled("Search  ", MUTED), Span::raw(self.query.clone())])
            .render(row(1), buf);
        if matches.is_empty() {
            Span::styled("No matching threads", MUTED).render(row(3), buf);
        }
        for (i, thread) in matches.iter().skip(start).take(height).enumerate() {
            let active = start + i == self.selected;
            Line::from(vec![
                Span::styled(if active { "❯ " } else { "  " }, ACCENT),
                Span::styled(format!("{:<10}", age(thread)), MUTED),
                Span::styled(
                    clean(&thread.title),
                    if active { ACCENT } else { Color::Reset },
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
