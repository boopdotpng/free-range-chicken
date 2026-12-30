//! Messages typed during a turn and not yet sent, one line each directly above the
//! composer: steers wait for the next tool boundary, next-turn messages for the turn to end.
//! Lines go when the engine confirms the steer or the next turn starts. Up takes steers back.
use super::theme::{accent, dim, muted};
use super::wrap::truncate;
use super::{Canvas, Component, Cx};
use chicken_view::controls::QueueKind;
use chicken_view::format::one_line;
use chicken_view::tuning::{QUEUE_GLYPH, QUEUE_ROWS, TRANSCRIPT_MARGIN};
use ratatui::layout::Rect;
use ratatui::text::{Line, Span};
use ratatui::widgets::Widget;

pub struct QueueLines;

impl Component for QueueLines {
    fn height(&mut self, _width: u16, cx: &Cx) -> u16 {
        let n = cx.session.queue.items.len();
        if n == 0 {
            return 0;
        }
        // One blank row on top keeps queued steers cleanly separated from the transcript.
        let rows = if n > QUEUE_ROWS { QUEUE_ROWS as u16 + 1 } else { n as u16 };
        rows + 1
    }

    fn render(&mut self, area: Rect, canvas: &mut Canvas, cx: &Cx) {
        if area.height <= 1 {
            return;
        }
        let top = area.y + 1;
        let avail_rows = (area.height - 1) as usize;
        // Show the newest drafts first, without changing delivery or ↑ restoration order.
        let items = &cx.session.queue.items;
        let visible = items.iter().rev().take(QUEUE_ROWS.min(avail_rows));
        let edit = items.iter().rev().position(|q| q.kind == QueueKind::Steer);
        let width = area.width.saturating_sub(2 * TRANSCRIPT_MARGIN);
        let row = |r: usize| Rect::new(area.x + TRANSCRIPT_MARGIN, top + r as u16, width, 1);
        let w = width as usize;
        for (r, q) in visible.enumerate() {
            let tag = match q.kind {
                QueueKind::Steer => "queued · ",
                QueueKind::NextTurn => "next turn · ",
            };
            let hint = if edit == Some(r) { "  · ↑ edit" } else { "" };
            let used = 2 + tag.chars().count() + hint.chars().count();
            let room = w.saturating_sub(used).max(8);
            let mut spans = vec![
                Span::styled(format!("{QUEUE_GLYPH} "), accent()),
                Span::styled(tag, dim()),
                Span::styled(summary(&q.text, room), muted()),
            ];
            if !hint.is_empty() {
                spans.push(Span::styled(hint, dim()));
            }
            Line::from(truncate(spans, w)).render(row(r), canvas.buf);
        }
        if items.len() > QUEUE_ROWS && avail_rows > QUEUE_ROWS {
            let more = format!("  +{} more", items.len() - QUEUE_ROWS);
            Line::styled(more, dim()).render(row(QUEUE_ROWS), canvas.buf);
        }
    }
}

/// First line, truncated; an ellipsis when lines were left out.
fn summary(text: &str, room: usize) -> String {
    if text.lines().filter(|l| !l.trim().is_empty()).nth(1).is_none() {
        return one_line(text, room);
    }
    let mut s = one_line(text, room.saturating_sub(1).max(1));
    if !s.ends_with('…') {
        s.push('…');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::buffer::Buffer;

    #[test]
    fn renders_newest_queued_messages_first_with_edit_hint_on_newest_steer() {
        let mut session = chicken_view::Session::new();
        for i in 1..=6 {
            session.queue.push_steer(format!("steer {i}"), format!("steer {i}"), vec![]);
        }
        let model = chicken_core::models::ModelInfo::default_model();
        let gallery = crate::images::Gallery::new(tokio::sync::mpsc::unbounded_channel().0);
        let cx = Cx {
            now: std::time::Instant::now(),
            session: &session,
            settings: chicken_core::engine::Settings {
                effort: model.default_effort,
                summary_mode: chicken_core::types::ReasoningSummaryMode::Off,
                fast: false,
                tool_mode: chicken_core::profile::ToolMode::Hybrid,
            },
            model: &model,
            gallery: &gallery,
            graphics: crate::images::Graphics::Halfblocks,
            details: false,
            yolo: false,
            dock_focused: false,
            quit_armed: None,
            quit_confirm: None,
            toast: None,
            stash: &[],
            reduced_motion: true,
            screen_height: 24,
            scrolled: false,
            mouse: true,
            root: &session,
            diffstat: None,
            agent: None,
        };
        let mut q = QueueLines;
        let h = q.height(80, &cx);
        assert_eq!(h, QUEUE_ROWS as u16 + 2);
        let area = Rect::new(0, 0, 80, h);
        let mut buf = Buffer::empty(area);
        q.render(area, &mut Canvas::new(&mut buf), &cx);
        let rows: Vec<String> = buf
            .content
            .chunks(80)
            .map(|r| r.iter().map(|c| c.symbol()).collect::<String>().trim_end().to_owned())
            .collect();
        assert!(rows[1].contains("steer 6") && rows[1].contains("↑ edit"), "got: {:?}", rows);
        assert!(rows[2].contains("steer 5") && !rows[2].contains("↑ edit"));
        assert!(rows[3].contains("steer 4"));
        assert!(rows[4].contains("steer 3"));
        assert!(rows[5].contains("+2 more"));
    }
}
