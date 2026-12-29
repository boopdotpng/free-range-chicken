//! Messages typed during a turn and not yet sent, one line each directly above the
//! composer: steers wait for the next tool boundary, next-turn messages for the turn to end.
//! Lines go when the engine confirms the steer or the next turn starts. Up takes steers back.
use super::theme::{accent, dim, muted};
use super::wrap::truncate;
use super::{Canvas, Component, Cx};
use chicken_view::controls::QueueKind;
use chicken_view::format::one_line;
use chicken_view::tuning::{QUEUE_GLYPH, QUEUE_ROWS};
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
        // Steers first: they go out at the next tool boundary, next-turn messages after.
        let mut items: Vec<_> = cx.session.queue.items.iter().collect();
        items.sort_by_key(|q| q.kind == QueueKind::NextTurn);
        let width = area.width.saturating_sub(2 * chicken_view::tuning::TRANSCRIPT_MARGIN);
        let w = width as usize;
        for (r, q) in items.iter().take(QUEUE_ROWS).enumerate() {
            if r >= avail_rows {
                return;
            }
            let (tag, hint) = match q.kind {
                QueueKind::Steer => ("queued · ", if r == 0 { "  · ↑ edit" } else { "" }),
                QueueKind::NextTurn => ("next turn · ", ""),
            };
            let used = 2 + tag.len() + hint.len();
            let room = w.saturating_sub(used).max(8);
            let mut spans = vec![
                Span::styled(format!("{QUEUE_GLYPH} "), accent()),
                Span::styled(tag, dim()),
                Span::styled(summary(&q.text, room), muted()),
            ];
            if !hint.is_empty() {
                spans.push(Span::styled(hint, dim()));
            }
            Line::from(truncate(spans, w)).render(
                Rect::new(area.x + chicken_view::tuning::TRANSCRIPT_MARGIN, top + r as u16, width, 1),
                canvas.buf,
            );
        }
        if items.len() > QUEUE_ROWS && avail_rows > QUEUE_ROWS {
            let more = format!("  +{} more", items.len() - QUEUE_ROWS);
            Line::styled(more, dim()).render(
                Rect::new(
                    area.x + chicken_view::tuning::TRANSCRIPT_MARGIN,
                    top + QUEUE_ROWS as u16,
                    width,
                    1,
                ),
                canvas.buf,
            );
        }
    }
}

/// First line, truncated; an ellipsis when lines were left out.
fn summary(text: &str, room: usize) -> String {
    if text.trim().lines().filter(|l| !l.trim().is_empty()).count() <= 1 {
        return one_line(text, room);
    }
    let mut s = one_line(text, room.saturating_sub(1).max(1));
    if !s.ends_with('…') {
        s.push('…');
    }
    s
}
