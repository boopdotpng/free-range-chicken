//! One summary per answer by default. Ctrl+O reveals the individual stretches.
use super::theme::{chip, dim, failed, green, ink, muted, settled, straw};
use super::wrap;
use chicken_view::activity::StepKind;
use chicken_view::format::{one_line, took};
use chicken_view::stretch::Beat;
use chicken_view::tuning::{self, FAILED_GLYPH};
use chicken_view::{Block, Item, Session, Stretch, Voice};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::HashSet;

const BULLET: usize = 2;
const DETAIL_PREFIX: &str = "  ⎿  ";
const DETAIL_CONT: &str = "     ";
const DETAIL_INDENT: usize = 5;
const COMMAND_ROWS: usize = 6;

/// Summarize all the work before an answer, even when progress messages split
/// it into several stretches. Use the same history for live and resumed turns.
pub fn focus_summary(before: &[Item], width: usize) -> Option<Line<'static>> {
    let mut edits = HashSet::new();
    let mut reads = HashSet::new();
    let (mut added, mut removed) = (0, 0);
    let (mut commands, mut searches, mut agents, mut other, mut failed_steps) = (0, 0, 0, 0, 0);
    let mut thought_ms: u64 = 0;
    let mut thought_tokens: u64 = 0;
    for item in before.iter().rev() {
        let st = match &item.block {
            Block::User(_) | Block::Assistant(_, Voice::Answer) => break,
            Block::Thought { elapsed_ms, tokens, .. } => {
                thought_tokens = thought_tokens.saturating_add(*tokens);
                thought_ms = thought_ms.saturating_add(elapsed_ms.unwrap_or(0));
                continue;
            }
            Block::Stretch(st) => st,
            _ => continue,
        };
        for step in &st.steps {
            if step.failed() && step.reason() != Some("interrupted") {
                failed_steps += 1;
            }
            let paths = if step.paths.is_empty() {
                &step.targets
            } else {
                &step.paths
            };
            if let Some((a, d)) = step.diffstat {
                added += a;
                removed += d;
            }
            if step.tool == "code" && !step.ops.is_empty() {
                // A `code` block can mix reads, searches, edits, bash, and agents.
                let mut had_edit = false;
                let mut had_read = false;
                for &op in &step.ops {
                    match op {
                        StepKind::Edit => had_edit = true,
                        StepKind::Read => had_read = true,
                        StepKind::Search => searches += 1,
                        StepKind::Run => commands += 1,
                        StepKind::Agent => agents += 1,
                        _ => other += 1,
                    }
                }
                if !step.failed() {
                    if had_edit {
                        edits.extend(paths);
                    } else if had_read {
                        reads.extend(paths.iter().filter(|p| !p.ends_with('/')));
                    }
                }
                continue;
            }
            match step.kind() {
                StepKind::Edit if !step.failed() => edits.extend(paths),
                StepKind::Read if !step.failed() => {
                    reads.extend(paths.iter().filter(|p| !p.ends_with('/')))
                }
                StepKind::Search => searches += 1,
                StepKind::Run if step.is_check() => commands += 1,
                StepKind::Agent => agents += 1,
                _ => other += 1,
            }
        }
    }
    let mut spans = vec![Span::raw("  ")];
    if thought_ms >= 2_000
        && let Some(dur) = took(thought_ms)
    {
        spans.push(Span::styled(format!("Thought for {dur}"), muted()));
        if thought_tokens > 0 {
            let size = chicken_view::format::tokens(thought_tokens);
            spans.push(Span::styled(format!(" ({size} tokens)"), muted()));
        }
    }
    for (count, verb, noun) in [
        (edits.len(), "edited", "file"),
        (reads.len(), "read", "file"),
        (searches, "ran", "search"),
        (commands, "ran", "shell command"),
        (agents, "launched", "agent"),
        (other, "made", "tool call"),
    ] {
        if count == 0 {
            continue;
        }
        let mut prefix = format!("{verb} ");
        if spans.len() == 1 {
            prefix[..1].make_ascii_uppercase();
        } else {
            spans.push(Span::styled(", ", muted()));
        }
        let suffix = if count == 1 {
            ""
        } else if noun == "search" {
            "es"
        } else {
            "s"
        };
        spans.push(Span::styled(prefix, muted()));
        spans.push(Span::styled(
            count.to_string(),
            Style::new().fg(muted()).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled(format!(" {noun}{suffix}"), muted()));
        if verb == "edited" {
            if added > 0 {
                spans.push(Span::styled(format!(" +{added}"), green()));
            }
            if removed > 0 {
                spans.push(Span::styled(format!(" −{removed}"), failed()));
            }
        }
    }
    if failed_steps > 0 {
        if spans.len() > 1 {
            spans.push(Span::styled(" · ", muted()));
        }
        spans.push(Span::styled(format!("{failed_steps} failed"), failed()));
    }
    (spans.len() > 1).then(|| Line::from(wrap::truncate(spans, width)))
}

#[derive(Default)]
pub struct Laid {
    pub lines: Vec<Line<'static>>,
    /// (row, activity ID) of subagent rows, to open that chick's view on click.
    pub agents: Vec<(usize, String)>,
    /// (row, job ID) of background job rows, to peek at its log tail on click.
    pub jobs: Vec<(usize, String)>,
    /// (row, label, path) of `read` image rows (click to expand).
    pub image_rows: Vec<(usize, String, std::path::PathBuf)>,
}

pub fn layout(st: &Stretch, session: &Session, width: usize, expanded: bool) -> Laid {
    if !expanded {
        return Laid::default();
    }

    let mut lines = Vec::new();
    let mut agents = Vec::new();
    let mut jobs = Vec::new();
    let mut image_rows = Vec::new();

    for beat in st.beats() {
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
    } else if beat.is_code {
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
                beat.targets
                    .first()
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
                ("Bash", cmd)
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
        let mut st = Stretch::new();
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
