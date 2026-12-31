//! Mermaid diagrams drawn as text, so they stream, wrap, select and copy like the prose around
//! them, in any terminal. A diagram that can't be drawn is shown as its source.
use merman::ascii::{AsciiLayoutProfile, AsciiRenderOptions, AsciiViewportPolicy, OverflowPolicy};
use merman::{AsciiRequest, OperationControl, RenderOutput, RenderRequest, Renderer};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

/// Longest one block may hold up a frame. A diagram usually takes about 1 ms.
const BUDGET: Duration = Duration::from_millis(40);
const MAX_SOURCE: usize = 20_000;
const CACHED: usize = 64;

/// Source, width, and whether it is still streaming in.
type Key = (String, usize, bool);
type Drawing = Option<Rc<Vec<String>>>;

thread_local! {
    static CACHE: RefCell<HashMap<Key, Drawing>> = RefCell::default();
    static DRAWING: Cell<bool> = const { Cell::new(false) };
}

/// Whether this thread is inside the renderer, whose panics are caught.
pub fn drawing() -> bool {
    DRAWING.get()
}

/// The diagram in at most `width` columns. While its block is `open`, as much as makes sense.
pub fn draw(src: &str, width: usize, open: bool) -> Drawing {
    if src.len() > MAX_SOURCE {
        return None;
    }
    let key = (src.to_owned(), width, open);
    if let Some(known) = CACHE.with_borrow(|c| c.get(&key).cloned()) {
        return known;
    }
    let until = Instant::now() + BUDGET;
    let drawn = if open { draw_open(src, width, until) } else { fit(src, width, until) };
    let drawn = drawn.map(Rc::new);
    CACHE.with_borrow_mut(|c| {
        if c.len() >= CACHED {
            c.clear();
        }
        c.insert(key, drawn.clone());
    });
    drawn
}

/// The longest beginning that is a diagram, with any groups it leaves open closed.
fn draw_open(src: &str, width: usize, until: Instant) -> Option<Vec<String>> {
    let mut rest = src.trim_end();
    while !rest.is_empty() && Instant::now() < until {
        for close in ["", "\nend", "\nend\nend", "\n}"] {
            if let Some(rows) = fit(&format!("{rest}{close}"), width, until) {
                return Some(rows);
            }
        }
        rest = rest.rfind('\n').map_or("", |end| rest[..end].trim_end());
    }
    None
}

fn fit(src: &str, width: usize, until: Instant) -> Option<Vec<String>> {
    render(src, width, until).or_else(|| render(&turned(src)?, width, until))
}

/// The same flowchart in the other direction, which may be narrower.
fn turned(src: &str) -> Option<String> {
    let header = src.lines().find(|l| {
        matches!(l.split_whitespace().next(), Some("flowchart" | "graph"))
    })?;
    let direction = header.split([' ', '\t', ';']).filter(|w| !w.is_empty()).nth(1).unwrap_or("TB");
    let other = match direction {
        "LR" | "RL" => "TD",
        "TD" | "TB" | "BT" => "LR",
        _ => return None,
    };
    let kind = header.split_whitespace().next()?;
    let turned = match header.split_once(direction) {
        Some((before, after)) => format!("{before}{other}{after}"),
        None => format!("{kind} {other}"),
    };
    Some(src.replacen(header, &turned, 1))
}

fn render(src: &str, width: usize, until: Instant) -> Option<Vec<String>> {
    let left = until.checked_duration_since(Instant::now())?;
    let attempt = |profile| {
        let request = AsciiRequest {
            options: AsciiRenderOptions::unicode().with_layout_profile(profile),
            viewport: AsciiViewportPolicy::with_max_width(width).overflow(OverflowPolicy::Error),
            ..Default::default()
        };
        let control = OperationControl::new().with_deadline(left);
        match Renderer::new().render(RenderRequest::ascii(src, control, request)) {
            Ok(RenderOutput::Ascii(Some(report))) => Some(report.text),
            _ => None,
        }
    };
    DRAWING.set(true);
    let text = std::panic::catch_unwind(|| {
        // Only some kinds of diagram have the tighter layout.
        attempt(AsciiLayoutProfile::Canonical).or_else(|| attempt(AsciiLayoutProfile::Compact))
    });
    DRAWING.set(false);
    let text = text.ok().flatten()?;
    let mut rows: Vec<String> = text.lines().map(|l| l.trim_end().to_owned()).collect();
    rows.truncate(rows.iter().rposition(|r| !r.is_empty())? + 1);
    Some(rows)
}

/// How to color a character of a drawing.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Ink {
    Label,
    Line,
    Mark,
}

/// A row split into runs of one ink.
pub fn inks(row: &str) -> Vec<(Ink, String)> {
    let mut runs: Vec<(Ink, String)> = Vec::new();
    for c in row.chars() {
        let ink = match c {
            '\u{2500}'..='\u{257f}' => Ink::Line,
            '\u{2580}'..='\u{259f}' | '\u{25a0}'..='\u{25ff}' => Ink::Mark,
            ' ' => runs.last().map_or(Ink::Label, |r| r.0),
            _ => Ink::Label,
        };
        match runs.last_mut() {
            Some((last, text)) if *last == ink => text.push(c),
            _ => runs.push((ink, c.to_string())),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;
    use unicode_width::UnicodeWidthStr;

    const FLOW: &str = "flowchart TD\n    A[Prompt] --> B{Provider?}\n    B -->|Codex| C[Responses]\n    B -->|Claude| D[Adapter]\n    subgraph Out\n      C --> E[Events]\n      D --> E\n    end\n";
    const SEQUENCE: &str = "sequenceDiagram\n    participant U as User\n    U->>Agent: prompt\n    loop each request\n        Agent-->>U: thinking\n    end\n";

    fn drawn(src: &str, width: usize) -> Option<String> {
        draw(src, width, false).map(|rows| rows.join("\n"))
    }

    #[test]
    fn draws_the_common_kinds() {
        for (src, label) in [
            (FLOW, "Provider?"),
            (SEQUENCE, "each request"),
            ("classDiagram\n  Animal <|-- Hen\n", "Hen"),
            ("stateDiagram-v2\n  [*] --> Idle\n", "Idle"),
            ("erDiagram\n  USER ||--o{ THREAD : owns\n", "THREAD"),
            ("pie title Spend\n  \"Claude\" : 45\n  \"Other\" : 55\n", "Claude"),
            ("mindmap\n  root((Hen))\n    Core\n", "Core"),
            ("gitGraph\n  commit\n  branch math\n  commit\n", "math"),
            ("gantt\n  dateFormat YYYY-MM-DD\n  Ship :a1, 2026-12-28, 3d\n", "Ship"),
            ("timeline\n  2026 : Hatched\n", "Hatched"),
        ] {
            let text = drawn(src, 100).unwrap_or_else(|| panic!("no drawing: {src}"));
            assert!(text.contains(label), "{text}");
        }
    }

    #[test]
    fn a_wide_flowchart_turns_and_a_hopeless_one_stays_source() {
        let wide = "flowchart LR\n  A[Read the config file] --> B[Parse all of the models] --> C[Connect to the provider]\n";
        let text = drawn(wide, 50).unwrap();
        assert!(text.lines().all(|l| l.width() <= 50), "{text}");
        assert!(text.contains('▼'), "{text}");
        assert_eq!(drawn(wide, 10), None);
        assert_eq!(drawn("flowchart LR\n  A[Start --> B{oops", 80), None);
        assert_eq!(drawn("not a diagram", 80), None);
    }

    /// Once something shows while streaming, something keeps showing.
    #[test]
    fn grows_as_it_streams() {
        for src in [FLOW, SEQUENCE] {
            let mut shown = 0;
            for (end, _) in src.match_indices('\n') {
                let rows = draw(&src[..=end], 100, true).map_or(0, |r| r.len());
                assert!(rows > 0 || shown == 0, "vanished after {:?}", &src[..end]);
                shown = rows;
            }
            assert!(shown > 0);
        }
    }

    #[test]
    fn splits_rows_by_ink() {
        let runs = inks("│ hi ├─►");
        let expected = [(Ink::Line, "│ "), (Ink::Label, "hi "), (Ink::Line, "├─"), (Ink::Mark, "►")];
        assert_eq!(runs, expected.map(|(ink, s)| (ink, s.to_owned())));
    }
}
