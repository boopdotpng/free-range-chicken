//! Pure conversation by default: stretches render nothing until `Ctrl+O` (`expanded == true`)
//! is toggled on, which reveals a compact per-step audit view.
use super::theme::{chip, dim, failed, green, ink, muted, settled, straw};
use super::wrap;
use chicken_view::activity::StepKind;
use chicken_view::format::{one_line, took};
use chicken_view::stretch::Beat;
use chicken_view::tuning::{self, FAILED_GLYPH};
use chicken_view::{Session, Stretch};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};

const BULLET: usize = 2;
const DETAIL_PREFIX: &str = "  ⎿  ";
const DETAIL_CONT: &str = "     ";
const DETAIL_INDENT: usize = 5;
const COMMAND_ROWS: usize = 6;

#[derive(Default)]
pub struct Laid {
    pub lines: Vec<Line<'static>>,
    pub trouble: bool,
    /// (row, activity ID) of subagent rows, to open that chick's view on click.
    pub agents: Vec<(usize, String)>,
    /// (row, job ID) of background job rows, to peek at its log tail on click.
    pub jobs: Vec<(usize, String)>,
    /// (row, label, path) of `read` image rows (click to expand).
    pub image_rows: Vec<(usize, String, std::path::PathBuf)>,
}

pub fn layout(st: &Stretch, session: &Session, width: usize, expanded: bool) -> Laid {
    let trouble = st.live() && st.trouble();
    if !expanded {
        return Laid {
            trouble,
            ..Laid::default()
        };
    }

    let mut lines = Vec::new();
    let mut agents = Vec::new();
    let mut jobs = Vec::new();
    let mut image_rows = Vec::new();

    for beat in st.beats(false) {
        let row = lines.len();
        if let Some(path) = &beat.image_path {
            let label = path.file_name().map_or_else(
                || path.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            image_rows.push((row, label, path.clone()));
        }
        if let Some(id) = &beat.agent {
            agents.push((row, id.clone()));
        }
        if let Some(id) = &beat.job
            && session.jobs.iter().any(|j| j.id == *id)
        {
            jobs.push((row, id.clone()));
        }
        lines.extend(step_lines(&beat, session, width));
    }

    Laid {
        lines,
        trouble,
        agents,
        jobs,
        image_rows,
    }
}

fn step_lines(beat: &Beat, session: &Session, width: usize) -> Vec<Line<'static>> {
    let bad = beat.ok == Some(false);
    let room = width.saturating_sub(BULLET).max(8);
    let detail_room = width.saturating_sub(DETAIL_INDENT).max(8);
    let quiet = Style::new().fg(dim()).add_modifier(Modifier::ITALIC);

    let (tool, arg) = if let Some(agent) = beat.agent.as_ref().and_then(|id| session.agents.get(id)) {
        ("Agent", agent.chick_title())
    } else if beat.verb == "js" {
        (
            "Code",
            beat.targets
                .first()
                .cloned()
                .unwrap_or_else(|| "script".into()),
        )
    } else {
        match beat.kind {
            StepKind::Read => (
                "Read",
                if beat.targets.is_empty() {
                    "files".into()
                } else {
                    beat.targets.join(", ")
                },
            ),
            StepKind::Search => (
                "Search",
                beat.patterns
                    .first()
                    .or(beat.targets.first())
                    .map(|p| format!("\"{p}\""))
                    .unwrap_or_else(|| "files".into()),
            ),
            StepKind::Edit => (
                "Edit",
                if beat.targets.is_empty() {
                    "file".into()
                } else {
                    beat.targets.join(", ")
                },
            ),
            StepKind::Run | StepKind::Other => {
                let cmd = beat
                    .command
                    .as_deref()
                    .filter(|c| !c.is_empty())
                    .map(str::to_owned)
                    .or_else(|| (!beat.targets.is_empty()).then(|| beat.targets.join(", ")))
                    .unwrap_or_else(|| "command".into());
                let label = beat.description.as_deref().unwrap_or("Bash");
                (label, cmd)
            }
            StepKind::Agent => (
                "Agent",
                beat.targets
                    .first()
                    .map(|t| tuning::chick_name(t))
                    .unwrap_or_else(|| "chick".into()),
            ),
            StepKind::Message => (
                "Message",
                beat.targets
                    .first()
                    .map(|t| tuning::chick_name(t))
                    .unwrap_or_else(|| "chick".into()),
            ),
            StepKind::Mcp => (
                "MCP",
                beat.targets
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "tool".into()),
            ),
            StepKind::Wait => (
                "Wait",
                beat.targets
                    .first()
                    .cloned()
                    .unwrap_or_else(|| "background work".into()),
            ),
        }
    };

    let is_chick = matches!(beat.kind, StepKind::Agent | StepKind::Message);
    let dot_color = if bad {
        failed()
    } else if beat.kind == StepKind::Edit {
        straw()
    } else if is_chick {
        chip()
    } else {
        dim()
    };
    let name_color = if is_chick {
        chip()
    } else if bad || beat.kind == StepKind::Edit {
        ink()
    } else {
        settled()
    };

    let mut end = Vec::new();
    if let Some((add, del)) = beat.diffstat {
        if add > 0 {
            end.push(Span::styled(format!("  +{add}"), green()));
        }
        if del > 0 {
            let gap = if add > 0 { " " } else { "  " };
            end.push(Span::styled(format!("{gap}−{del}"), failed()));
        }
    }
    if beat.background && beat.ok.is_none() {
        end.push(Span::styled(
            format!("  {} background", tuning::JOB_GLYPH),
            dim(),
        ));
    } else if bad {
        let reason = beat.reason.as_deref().unwrap_or("failed");
        end.push(Span::styled(format!("  {FAILED_GLYPH} {reason}"), failed()));
    } else if let Some(dur) = beat.took_ms.and_then(took) {
        end.push(Span::styled(format!(" · {dur}"), dim()));
    }
    if beat.image_path.is_some() {
        end.push(Span::styled("  view", dim()));
    }
    let end_w = wrap::width(&end);

    let full = vec![
        Span::styled(
            tool.to_owned(),
            Style::new().fg(name_color).add_modifier(Modifier::BOLD),
        ),
        Span::styled("(", dim()),
        Span::styled(arg, if is_chick { chip() } else { muted() }),
        Span::styled(")", dim()),
    ];
    let mut wrapped = wrap::wrap(&full, room);
    if wrapped.len() > COMMAND_ROWS {
        wrapped.truncate(COMMAND_ROWS);
        wrapped[COMMAND_ROWS - 1].push(Span::styled("…", dim()));
    }
    match wrapped.last_mut() {
        Some(row) if wrap::width(row) + end_w <= room => row.extend(end),
        _ if !end.is_empty() => wrapped.push(wrap::truncate(end, room)),
        _ => {}
    }

    let mut out: Vec<Line<'static>> = wrapped
        .into_iter()
        .enumerate()
        .map(|(i, row)| {
            let mut line = vec![if i == 0 {
                Span::styled("● ", dot_color)
            } else {
                Span::raw("  ")
            }];
            line.extend(row);
            Line::from(wrap::truncate(line, width))
        })
        .collect();

    let mut detail_idx = 0usize;
    let mut push_detail = |text: String| {
        let prefix = if detail_idx == 0 {
            DETAIL_PREFIX
        } else {
            DETAIL_CONT
        };
        detail_idx += 1;
        let mut row = vec![Span::styled(prefix, dim())];
        row.extend(wrap::truncate(
            vec![Span::styled(one_line(&text, detail_room), quiet)],
            detail_room,
        ));
        out.push(Line::from(wrap::truncate(row, width)));
    };

    if bad
        && let Some(hint) = &beat.error_hint
    {
        push_detail(hint.clone());
    }
    for note in &beat.notes {
        push_detail(note.clone());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use chicken_view::Outcome;
    use chicken_view::stretch::Step;
    use std::time::Instant;

    fn text(lines: &[Line]) -> Vec<String> {
        lines
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
            .collect()
    }

    #[test]
    fn default_hides_stretches_and_ctrl_o_expands_steps() {
        let now = Instant::now();
        let mut st = Stretch::new(now);
        let mut read = Step::new(None, "read", now);
        read.targets.push("live.rs".into());
        read.finish(Outcome::Ok, now);
        st.steps.push(read);

        let mut edit = Step::new(None, "edit", now);
        edit.targets.push("live.rs".into());
        edit.diffstat = Some((12, 3));
        edit.finish(Outcome::Ok, now);
        st.steps.push(edit);

        let mut bash = Step::new(None, "bash", now);
        bash.command = Some("cargo test -p chicken-view".into());
        bash.finish(Outcome::Failed("exit 101".into()), now);
        bash.error_hint = Some("panicked at live.rs:42".into());
        st.steps.push(bash);
        st.ended = Some(now);

        let session = Session::new();
        assert!(layout(&st, &session, 100, false).lines.is_empty());

        let expanded = text(&layout(&st, &session, 100, true).lines);
        assert_eq!(expanded[0], "● Read(live.rs)");
        assert_eq!(expanded[1], "● Edit(live.rs)  +12 −3");
        assert_eq!(expanded[2], "● Bash(cargo test -p chicken-view)  ✗ exit 101");
        assert_eq!(expanded[3], "  ⎿  panicked at live.rs:42");
    }
}
