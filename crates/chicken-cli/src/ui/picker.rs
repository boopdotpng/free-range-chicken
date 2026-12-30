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

/// What a key did to the standalone picker.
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

fn matching<'a>(
    threads: &'a [ThreadSummary],
    query: &str,
) -> impl Iterator<Item = &'a ThreadSummary> {
    let needle = query.to_lowercase();
    threads.iter().filter(move |t| {
        needle.is_empty() || t.title.to_lowercase().contains(&needle) || t.id.contains(&needle)
    })
}

/// Shared filter/selection state for both `chicken resume` and in-TUI `/resume`.
#[derive(Default)]
struct FilterState {
    query: String,
    selected: usize,
}

impl FilterState {
    fn up(&mut self) {
        self.selected = self.selected.saturating_sub(1);
    }

    fn down(&mut self, threads: &[ThreadSummary]) {
        let max = matching(threads, &self.query).count().saturating_sub(1);
        self.selected = (self.selected + 1).min(max);
    }

    fn backspace(&mut self) {
        self.query.pop();
        self.selected = 0;
    }

    fn push_char(&mut self, c: char) {
        self.query.push(c);
        self.selected = 0;
    }

    fn selected_thread<'a>(&self, threads: &'a [ThreadSummary]) -> Option<&'a ThreadSummary> {
        matching(threads, &self.query).nth(self.selected)
    }
}

pub struct ThreadPicker<'a> {
    threads: &'a [ThreadSummary],
    state: FilterState,
}

impl<'a> ThreadPicker<'a> {
    pub fn new(threads: &'a [ThreadSummary]) -> Self {
        Self {
            threads,
            state: FilterState::default(),
        }
    }

    /// Draws the picker; returns where the cursor goes.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
        if area.width < 16 || area.height < 5 {
            return None;
        }
        let matches: Vec<_> = matching(self.threads, &self.state.query).collect();
        self.state.selected = self.state.selected.min(matches.len().saturating_sub(1));
        let row = |y| Rect::new(area.x + 1, area.y + y, area.width - 2, 1);
        let height = area.height as usize - 4;
        let start = self
            .state
            .selected
            .saturating_sub(height / 2)
            .min(matches.len().saturating_sub(height));
        Span::styled("Resume a thread", accent())
            .bold()
            .render(row(0), buf);
        Line::from(vec![
            Span::styled("Search  ", muted()),
            Span::raw(self.state.query.clone()),
        ])
        .render(row(1), buf);
        if matches.is_empty() {
            Span::styled("No matching threads", muted()).render(row(3), buf);
        }
        for (i, thread) in matches.iter().skip(start).take(height).enumerate() {
            let active = start + i == self.state.selected;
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
            area.x + (9 + self.state.query.width()).min(area.width as usize - 1) as u16,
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
                    if let Some(thread) = self.state.selected_thread(self.threads) {
                        return Picked::Thread(thread.id.clone());
                    }
                }
                KeyCode::Up => self.state.up(),
                KeyCode::Down => self.state.down(self.threads),
                KeyCode::Backspace => self.state.backspace(),
                KeyCode::Char(c)
                    if !c.is_control()
                        && !k
                            .modifiers
                            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) =>
                {
                    self.state.push_char(c);
                }
                _ => {}
            },
            Event::Paste(s) => {
                self.state
                    .query
                    .push_str(&clean(s.trim()).replace('\n', " "));
                self.state.selected = 0;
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

/// Compact bottom-anchored `/resume` overlay inside the TUI.
pub struct ResumeOverlay {
    threads: Vec<ThreadSummary>,
    current: String,
    state: FilterState,
    /// Clickable rows: `(screen_row, match_index, thread_id)`.
    hits: Vec<(u16, usize, String)>,
}

impl ResumeOverlay {
    pub fn new(threads: Vec<ThreadSummary>, current: String) -> Self {
        Self {
            threads,
            current,
            state: FilterState::default(),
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
        let matches: Vec<_> = matching(&self.threads, &self.state.query).collect();
        self.state.selected = self.state.selected.min(matches.len().saturating_sub(1));
        let max_list = area.height.saturating_sub(6).min(10) as usize;
        let list_rows = matches.len().max(1).min(max_list);
        let panel = canvas.panel(area, list_rows as u16 + 6, "Resume ", "");
        let row = super::panel::rows(panel);

        Line::from(vec![
            Span::styled("Search  ", dim()),
            Span::styled(self.state.query.clone(), ink()),
        ])
        .render(row(1), canvas.buf);
        let cx_pos = (panel.x + 2 + 8 + self.state.query.width() as u16)
            .min(panel.right().saturating_sub(2));
        canvas.cursor = Some((cx_pos, panel.y + 1));

        if matches.is_empty() {
            Span::styled("  No matching threads", muted()).render(row(3), canvas.buf);
        } else {
            let start = self
                .state
                .selected
                .saturating_sub(list_rows.saturating_sub(1))
                .min(matches.len().saturating_sub(list_rows));
            for (i, thread) in matches.iter().skip(start).take(list_rows).enumerate() {
                let active = start + i == self.state.selected;
                let is_cur = thread.id == self.current;
                let sy = panel.y + 3 + i as u16;
                self.hits.push((sy, start + i, thread.id.clone()));
                let spans = vec![
                    Span::styled(if active { "❯ " } else { "  " }, accent()),
                    Span::styled(if is_cur { "● " } else { "  " }, straw()),
                    Span::styled(format!("{:<8} ", age(thread)), dim()),
                    Span::styled(clean(&thread.title), super::panel::choice_style(active)),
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
            KeyCode::Up => self.state.up(),
            KeyCode::Down => self.state.down(&self.threads),
            KeyCode::Backspace => self.state.backspace(),
            KeyCode::Enter => {
                if let Some(thread) = self.state.selected_thread(&self.threads) {
                    return self.open(&thread.id);
                }
            }
            KeyCode::Char(c)
                if !c.is_control()
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::ALT | KeyModifiers::SUPER) =>
            {
                self.state.push_char(c);
            }
            _ => {}
        }
        Outcome::Handled
    }
}

impl Overlay for ResumeOverlay {
    fn click(&mut self, _col: u16, row: u16) -> Outcome {
        if let Some((_, idx, id)) = self.hits.iter().find(|(y, _, _)| *y == row) {
            if self.state.selected == *idx {
                return self.open(id);
            }
            self.state.selected = *idx;
            return Outcome::Handled;
        }
        Outcome::Ignored
    }
}
