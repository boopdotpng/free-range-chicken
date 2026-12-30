//! Word wrapping for styled text. Breaks after spaces; a word longer than the row breaks by
//! grapheme. Widths are display columns, so wide characters and emoji don't drift.
use ratatui::style::Style;
use ratatui::text::Span;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Wrap `spans` into rows of at most `width` columns. Spaces at a break are dropped.
pub fn wrap(spans: &[Span<'static>], width: usize) -> Vec<Vec<Span<'static>>> {
    let width = width.max(1);
    let mut rows: Vec<Vec<(String, Style)>> = vec![Vec::new()];
    let mut cols = 0;
    // Pending word (graphemes with styles) not yet placed, and its width.
    let mut word: Vec<(&str, Style)> = Vec::new();
    let mut word_cols = 0;
    let place = |rows: &mut Vec<Vec<(String, Style)>>, g: &str, style: Style| {
        let row = rows.last_mut().expect("at least one row");
        match row.last_mut() {
            Some((text, s)) if *s == style => text.push_str(g),
            _ => row.push((g.to_owned(), style)),
        }
    };
    let flush_word = |rows: &mut Vec<Vec<(String, Style)>>,
                      cols: &mut usize,
                      word: &mut Vec<(&str, Style)>,
                      word_cols: &mut usize| {
        if *cols > 0 && *cols + *word_cols > width {
            rows.push(Vec::new());
            *cols = 0;
        }
        for (g, style) in word.drain(..) {
            let w = g.width();
            if *cols + w > width && *cols > 0 {
                rows.push(Vec::new());
                *cols = 0;
            }
            place(rows, g, style);
            *cols += w;
        }
        *word_cols = 0;
    };
    for span in spans {
        for g in span.content.graphemes(true) {
            if g == "\n" || g == "\r\n" {
                flush_word(&mut rows, &mut cols, &mut word, &mut word_cols);
                rows.push(Vec::new());
                cols = 0;
            } else if g == " " {
                flush_word(&mut rows, &mut cols, &mut word, &mut word_cols);
                if cols > 0 && cols < width {
                    place(&mut rows, g, span.style);
                    cols += 1;
                } else if cols >= width {
                    // The space is the break.
                    rows.push(Vec::new());
                    cols = 0;
                }
            } else {
                word.push((g, span.style));
                word_cols += g.width();
            }
        }
    }
    flush_word(&mut rows, &mut cols, &mut word, &mut word_cols);
    rows.into_iter()
        .map(|row| {
            let mut spans: Vec<Span<'static>> =
                row.into_iter().map(|(t, s)| Span::styled(t, s)).collect();
            // Trailing spaces at a break would only show as background.
            if let Some(last) = spans.last_mut() {
                let trimmed = last.content.trim_end_matches(' ').to_owned();
                last.content = trimmed.into();
            }
            spans.retain(|s| !s.content.is_empty());
            spans
        })
        .collect()
}

/// Display width of spans.
pub fn width(spans: &[Span]) -> usize {
    spans.iter().map(|s| s.content.width()).sum()
}

/// Cut spans to `max` columns, ending with `…` if anything was dropped.
pub fn truncate(spans: Vec<Span<'static>>, max: usize) -> Vec<Span<'static>> {
    if max == 0 {
        return Vec::new();
    }
    if width(&spans) <= max {
        return spans;
    }
    let mut out = Vec::new();
    let mut cols = 0;
    for span in spans {
        let mut text = String::new();
        for g in span.content.graphemes(true) {
            if cols + g.width() + 1 > max {
                out.push(Span::styled(text, span.style));
                out.push(Span::styled("…", span.style));
                return out;
            }
            cols += g.width();
            text.push_str(g);
        }
        out.push(Span::styled(text, span.style));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn texts(rows: Vec<Vec<Span<'static>>>) -> Vec<String> {
        rows.iter()
            .map(|r| r.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn wraps_words_across_styles() {
        let bold = Style::new().bold();
        let spans = vec![Span::raw("hello "), Span::styled("bold words", bold), Span::raw(" end")];
        assert_eq!(texts(wrap(&spans, 11)), ["hello bold", "words end"]);
        let rows = wrap(&spans, 11);
        assert_eq!(rows[0][1].style, bold);
        assert_eq!(texts(wrap(&[Span::raw("abcdefghij")], 4)), ["abcd", "efgh", "ij"]);
        assert_eq!(texts(wrap(&[Span::raw("a\nb")], 4)), ["a", "b"]);
        assert_eq!(texts(wrap(&[Span::raw("")], 4)), [""]);
        assert_eq!(texts(wrap(&[Span::raw("日本語のテキスト")], 6)), ["日本語", "のテキ", "スト"]);
    }

    #[test]
    fn truncates_with_ellipsis() {
        let t = truncate(vec![Span::raw("abcdef")], 4);
        assert_eq!(texts(vec![t]), ["abc…"]);
        assert!(truncate(vec![Span::raw("abcdef")], 0).is_empty());
        assert_eq!(texts(wrap(&[Span::raw("a\r\nb")], 4)), ["a", "b"]);
    }
}
