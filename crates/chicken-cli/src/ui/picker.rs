//! `chicken resume` / `chicken -r` and in-TUI `/resume`: search this folder's threads, or
//! press `Ctrl+A` to browse and search across all folders.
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
use std::path::{Path, PathBuf};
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

fn short_cwd(path: &Path) -> String {
    if let Some(home) = std::env::var_os("HOME")
        && let Ok(rest) = path.strip_prefix(home)
    {
        return if rest.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~/{}", rest.display())
        };
    }
    path.display().to_string()
}

fn matching<'a>(
    threads: &'a [ThreadSummary],
    cwd: &'a Path,
    show_all: bool,
    query: &str,
) -> Vec<&'a ThreadSummary> {
    let tokens: Vec<String> = query
        .split_whitespace()
        .map(str::to_lowercase)
        .collect();
    threads
        .iter()
        .filter(|t| {
            if !show_all && t.cwd != cwd {
                return false;
            }
            if tokens.is_empty() {
                return true;
            }
            let title_low = t.title.to_lowercase();
            let id_low = t.id.to_lowercase();
            let cwd_low = if show_all {
                format!(
                    "{} {}",
                    t.cwd.display().to_string().to_lowercase(),
                    short_cwd(&t.cwd).to_lowercase()
                )
            } else {
                String::new()
            };
            tokens.iter().all(|tok| {
                title_low.contains(tok)
                    || id_low.contains(tok)
                    || (!cwd_low.is_empty() && cwd_low.contains(tok))
            })
        })
        .collect()
}

/// Shared filter/selection state for both `chicken resume` and in-TUI `/resume`.
#[derive(Default)]
struct FilterState {
    query: String,
    selected: usize,
    show_all: bool,
}

enum FilterKey {
    Cancel,
    Select(String),
    Updated,
    Ignored,
}

impl FilterState {
    fn selected_thread<'a>(
        &self,
        threads: &'a [ThreadSummary],
        cwd: &'a Path,
    ) -> Option<&'a ThreadSummary> {
        matching(threads, cwd, self.show_all, &self.query)
            .into_iter()
            .nth(self.selected)
    }

    fn visible_window<'a>(
        &mut self,
        threads: &'a [ThreadSummary],
        cwd: &'a Path,
        max_items: usize,
        center: bool,
    ) -> (Vec<&'a ThreadSummary>, usize) {
        let matches = matching(threads, cwd, self.show_all, &self.query);
        self.selected = self.selected.min(matches.len().saturating_sub(1));
        let anchor = if center {
            max_items / 2
        } else {
            max_items.saturating_sub(1)
        };
        let start = self
            .selected
            .saturating_sub(anchor)
            .min(matches.len().saturating_sub(max_items));
        (matches, start)
    }

    fn handle_key(
        &mut self,
        key: &KeyEvent,
        threads: &[ThreadSummary],
        cwd: &Path,
        ctrl_cancel: bool,
    ) -> FilterKey {
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            if matches!(key.code, KeyCode::Char('a' | 'A')) {
                self.show_all = !self.show_all;
                self.selected = 0;
                return FilterKey::Updated;
            }
            return if ctrl_cancel && matches!(key.code, KeyCode::Char('c' | 'd')) {
                FilterKey::Cancel
            } else {
                FilterKey::Ignored
            };
        }
        match key.code {
            KeyCode::Esc => return FilterKey::Cancel,
            KeyCode::Enter => {
                if let Some(thread) = self.selected_thread(threads, cwd) {
                    return FilterKey::Select(thread.id.clone());
                }
            }
            KeyCode::Up => self.selected = self.selected.saturating_sub(1),
            KeyCode::Down => {
                let max = matching(threads, cwd, self.show_all, &self.query)
                    .len()
                    .saturating_sub(1);
                self.selected = (self.selected + 1).min(max);
            }
            KeyCode::Backspace => {
                self.query.pop();
                self.selected = 0;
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
        FilterKey::Updated
    }
}

pub struct ThreadPicker<'a> {
    threads: &'a [ThreadSummary],
    cwd: PathBuf,
    state: FilterState,
}

impl<'a> ThreadPicker<'a> {
    pub fn new(threads: &'a [ThreadSummary], cwd: PathBuf) -> Self {
        Self {
            threads,
            cwd,
            state: FilterState::default(),
        }
    }

    /// Draws the picker; returns where the cursor goes.
    pub fn render(&mut self, area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
        if area.width < 20 || area.height < 6 {
            return None;
        }
        let body_rows = area.height as usize - 5;
        let stride = if self.state.show_all { 2 } else { 1 };
        let max_items = (body_rows / stride).max(1);
        let (matches, start) =
            self.state
                .visible_window(self.threads, &self.cwd, max_items, true);
        let row = |y| Rect::new(area.x + 1, area.y + y, area.width - 2, 1);

        let mut head = vec![Span::styled("Resume thread", accent()).bold()];
        if self.state.show_all {
            head.push(Span::styled("  · all folders", muted()));
        } else {
            head.push(Span::styled(format!("  · {}", short_cwd(&self.cwd)), dim()));
        }
        Line::from(head).render(row(0), buf);

        Line::from(vec![
            Span::styled("Search  ", muted()),
            if self.state.query.is_empty() {
                Span::styled(
                    if self.state.show_all {
                        "type to search title or folder"
                    } else {
                        "type to search"
                    },
                    dim(),
                )
            } else {
                Span::raw(self.state.query.clone())
            },
        ])
        .render(row(1), buf);

        if matches.is_empty() {
            let msg = if self.state.query.is_empty() && !self.state.show_all {
                "No threads in this folder yet"
            } else {
                "No matching threads"
            };
            Span::styled(msg, muted()).render(row(3), buf);
        } else {
            for (i, thread) in matches.iter().skip(start).take(max_items).enumerate() {
                let active = start + i == self.state.selected;
                let base_y = 3 + (i * stride) as u16;
                if self.state.show_all {
                    Line::from(vec![
                        Span::styled(if active { "❯ " } else { "  " }, accent()),
                        Span::styled(
                            clean(&thread.title),
                            if active { accent() } else { Color::Reset },
                        ),
                    ])
                    .render(row(base_y), buf);
                    if (base_y as usize) + 1 < area.height as usize - 1 {
                        Line::from(vec![
                            Span::raw("  "),
                            Span::styled(
                                format!("{} · {}", age(thread), short_cwd(&thread.cwd)),
                                dim(),
                            ),
                        ])
                        .render(row(base_y + 1), buf);
                    }
                } else {
                    Line::from(vec![
                        Span::styled(if active { "❯ " } else { "  " }, accent()),
                        Span::styled(format!("{:<10}", age(thread)), muted()),
                        Span::styled(
                            clean(&thread.title),
                            if active { accent() } else { Color::Reset },
                        ),
                    ])
                    .render(row(base_y), buf);
                }
            }
        }

        let toggle_hint = if self.state.show_all {
            "ctrl+a current folder only"
        } else {
            "ctrl+a to show all threads"
        };
        Span::styled(
            format!("{toggle_hint} · ↑↓ select · ↵ resume · esc close"),
            dim(),
        )
        .render(row(area.height - 1), buf);

        Some((
            area.x + (9 + self.state.query.width()).min(area.width as usize - 1) as u16,
            area.y + 1,
        ))
    }

    pub fn input(&mut self, event: Event) -> Picked {
        match event {
            Event::Key(k) if k.kind != KeyEventKind::Release => {
                match self.state.handle_key(&k, self.threads, &self.cwd, true) {
                    FilterKey::Cancel => return Picked::Cancel,
                    FilterKey::Select(id) => return Picked::Thread(id),
                    FilterKey::Updated | FilterKey::Ignored => {}
                }
            }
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
pub async fn pick_thread(threads: &[ThreadSummary], cwd: PathBuf) -> anyhow::Result<Option<String>> {
    use futures_util::StreamExt;
    let mut term = ratatui::try_init()?;
    let _restore = crate::term::Restore;
    let mut keys = crossterm::event::EventStream::new();
    let mut picker = ThreadPicker::new(threads, cwd);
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
    cwd: PathBuf,
    current: String,
    state: FilterState,
    /// Clickable rows: `(screen_row, match_index, thread_id)`.
    hits: Vec<(u16, usize, String)>,
}

impl ResumeOverlay {
    pub fn new(threads: Vec<ThreadSummary>, cwd: PathBuf, current: String) -> Self {
        Self {
            threads,
            cwd,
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
        let stride = if self.state.show_all { 2usize } else { 1usize };
        let max_body = area.height.saturating_sub(6).min(12) as usize;
        let max_items = (max_body / stride).max(1);
        let total_matches = matching(&self.threads, &self.cwd, self.state.show_all, &self.state.query).len();
        let shown_items = total_matches.min(max_items);
        let body_rows = (shown_items * stride).max(1);
        let (matches, start) =
            self.state
                .visible_window(&self.threads, &self.cwd, max_items, false);
        let title = if self.state.show_all {
            "Resume · all folders "
        } else {
            "Resume "
        };
        let panel = canvas.panel(area, body_rows as u16 + 6, title, "");
        let row = super::panel::rows(panel);

        Line::from(vec![
            Span::styled("Search  ", dim()),
            if self.state.query.is_empty() {
                Span::styled(
                    if self.state.show_all {
                        "type to search title or folder"
                    } else {
                        "type to search"
                    },
                    dim(),
                )
            } else {
                Span::styled(self.state.query.clone(), ink())
            },
        ])
        .render(row(1), canvas.buf);
        let cx_pos = (panel.x + 2 + 8 + self.state.query.width() as u16)
            .min(panel.right().saturating_sub(2));
        canvas.cursor = Some((cx_pos, panel.y + 1));

        if matches.is_empty() {
            let msg = if self.state.query.is_empty() && !self.state.show_all {
                "  No threads in this folder yet"
            } else {
                "  No matching threads"
            };
            Span::styled(msg, muted()).render(row(3), canvas.buf);
        } else {
            for (i, thread) in matches.iter().skip(start).take(max_items).enumerate() {
                let active = start + i == self.state.selected;
                let is_cur = thread.id == self.current;
                let sy = panel.y + 3 + (i * stride) as u16;
                self.hits.push((sy, start + i, thread.id.clone()));
                if self.state.show_all {
                    let spans = vec![
                        Span::styled(if active { "❯ " } else { "  " }, accent()),
                        Span::styled(if is_cur { "● " } else { "  " }, straw()),
                        Span::styled(clean(&thread.title), super::panel::choice_style(active)),
                    ];
                    canvas.choice(panel, sy, active, spans);
                    if sy + 1 < panel.bottom().saturating_sub(1) {
                        self.hits.push((sy + 1, start + i, thread.id.clone()));
                        let meta = vec![
                            Span::raw("    "),
                            Span::styled(
                                format!("{} · {}", age(thread), short_cwd(&thread.cwd)),
                                dim(),
                            ),
                        ];
                        canvas.choice(panel, sy + 1, active, meta);
                    }
                } else {
                    let spans = vec![
                        Span::styled(if active { "❯ " } else { "  " }, accent()),
                        Span::styled(if is_cur { "● " } else { "  " }, straw()),
                        Span::styled(format!("{:<8} ", age(thread)), dim()),
                        Span::styled(clean(&thread.title), super::panel::choice_style(active)),
                    ];
                    canvas.choice(panel, sy, active, spans);
                }
            }
        }

        let toggle_hint = if self.state.show_all {
            "ctrl+a current folder only"
        } else {
            "ctrl+a to show all threads"
        };
        Line::styled(
            format!("{toggle_hint} · ↑↓ select · ↵ resume · esc close"),
            dim(),
        )
        .render(row(panel.height.saturating_sub(1)), canvas.buf);
    }

    fn key(&mut self, key: &KeyEvent, _cx: &Cx) -> Outcome {
        match self.state.handle_key(key, &self.threads, &self.cwd, false) {
            FilterKey::Cancel => Outcome::Act(Action::Back),
            FilterKey::Select(id) => self.open(&id),
            FilterKey::Updated => Outcome::Handled,
            FilterKey::Ignored => Outcome::Ignored,
        }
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

    fn scroll(&mut self, delta: i32) -> bool {
        let count = matching(&self.threads, &self.cwd, self.state.show_all, &self.state.query).len();
        if count == 0 || delta == 0 {
            return false;
        }
        let prev = self.state.selected;
        if delta > 0 {
            self.state.selected = self.state.selected.saturating_sub(1);
        } else {
            self.state.selected = (self.state.selected + 1).min(count - 1);
        }
        self.state.selected != prev
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn sample(id: &str, title: &str, cwd: &str) -> ThreadSummary {
        ThreadSummary {
            id: id.into(),
            title: title.into(),
            cwd: PathBuf::from(cwd),
            modified: SystemTime::now(),
        }
    }

    #[test]
    fn ctrl_a_toggles_all_folders_and_searches_folders_and_titles() {
        let threads = vec![
            sample("1", "Lean guide", "/Users/boop/code/lean"),
            sample("2", "Fable live frontier", "/Users/boop/code/builds/free-range-chicken"),
        ];
        let cwd = PathBuf::from("/Users/boop/code/lean");
        let mut st = FilterState::default();
        assert_eq!(matching(&threads, &cwd, st.show_all, &st.query).len(), 1);

        // Ctrl+A toggles to all folders.
        let ctrl_a = KeyEvent::new(KeyCode::Char('a'), KeyModifiers::CONTROL);
        st.handle_key(&ctrl_a, &threads, &cwd, false);
        assert!(st.show_all);
        assert_eq!(matching(&threads, &cwd, st.show_all, &st.query).len(), 2);

        // Searching by folder name matches cross-folder threads.
        st.query = "free-range".into();
        let m = matching(&threads, &cwd, st.show_all, &st.query);
        assert_eq!(m.len(), 1);
        assert_eq!(m[0].id, "2");
    }
}
