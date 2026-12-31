//! Rebuilding a visible [`Session`] timeline from persisted `HistoryItem`s on `/resume`.
use super::{
    AgentView, Block, QuestionEntry, QuestionOutcome, Session, Tone, Voice, fence_divider,
    question_block, step_at,
};
use crate::activity::{self, StepKind};
use crate::format::{clean, one_line};
use crate::stretch::Outcome;
use chicken_core::engine::{YOLO_DISABLED_NOTICE, YOLO_ENABLED_NOTICE, is_legacy_job_notification};
use chicken_core::handoff::{COMPACTION_HEADER, previous_transcript};
use chicken_core::types::{HistoryItem, UserSource};
use std::collections::HashMap;
use std::time::Instant;

/// A user-role input isn't necessarily a message from the user. Only use text
/// recognition for old, untagged inputs; an explicit human source always wins.
fn restored_input(source: UserSource, text: &str) -> Option<Block> {
    match source {
        UserSource::Wakeup => None,
        UserSource::Legacy if is_legacy_job_notification(text) => None,
        UserSource::Interrupted => Some(Block::Note("Interrupted".into(), Tone::Muted)),
        UserSource::Recovery => Some(Block::Note(
            "Response interrupted after running tools".into(),
            Tone::Error,
        )),
        UserSource::Context if text.starts_with("<agent>\n") => None,
        UserSource::Context if text == YOLO_ENABLED_NOTICE => Some(fence_divider(true, false)),
        UserSource::Context if text == YOLO_DISABLED_NOTICE => Some(fence_divider(false, false)),
        UserSource::Context if text.starts_with(chicken_core::engine::USER_SHELL_TAG) => {
            let (command, output, exit_code, interrupted) =
                chicken_core::engine::parse_user_shell_item(text)?;
            Some(Block::Shell {
                command: clean(&command),
                output,
                exit_code,
                running: false,
                interrupted,
            })
        }
        UserSource::Context | UserSource::Legacy => {
            let Some(path) = previous_transcript(text) else {
                return Some(Block::User(clean(text)));
            };
            let label = if text.starts_with(COMPACTION_HEADER) {
                "context compacted"
            } else {
                "continued from an earlier thread"
            };
            Some(Block::Divider { text: label.into(), detail: clean(path) })
        }
        UserSource::Human => Some(Block::User(clean(text))),
    }
}


impl Session {
    /// Rebuild the visible conversation, not the model's full input. Returns how many user
    /// images it had, so new attachments continue the numbering.
    pub fn restore(&mut self, history: &[HistoryItem]) -> usize {
        let now = Instant::now();
        let mut images = 0;
        let mut pending_calls = HashMap::new();
        let mut ask_calls: std::collections::HashSet<&str> = std::collections::HashSet::new();
        for item in history {
            match item {
                HistoryItem::User {
                    source,
                    text,
                    images: imgs,
                    audio,
                    questions,
                } => {
                    if !questions.is_empty() {
                        self.close_stretch(now);
                        for resp in questions {
                            self.push(question_block(resp), true);
                        }
                    }
                    // A notification isn't a new speaker and shouldn't split a tool receipt.
                    let source = if imgs.is_empty() && audio.is_empty() {
                        *source
                    } else {
                        UserSource::Human
                    };
                    let Some(block) = restored_input(source, text) else { continue };
                    if matches!(block, Block::User(_)) {
                        self.promote_final_answer();
                    }
                    self.close_stretch(now);
                    self.push(block, true);
                    for image in imgs {
                        images += 1;
                        let label = match &image.label {
                            Some(l) if l.starts_with("Image #") => format!("[{l}]"),
                            _ => format!("[Image #{images}]"),
                        };
                        self.push_image(image, label);
                    }
                }
                HistoryItem::Reasoning { summary, .. } if !summary.is_empty() => {
                    let joined = summary
                        .iter()
                        .map(|s| s.trim())
                        .filter(|s| !s.is_empty())
                        .collect::<Vec<_>>()
                        .join("\n\n");
                    if !joined.is_empty() {
                        self.push(
                            Block::Thought {
                                tokens: 0,
                                text: clean(&joined),
                                elapsed_ms: None,
                            },
                            false,
                        );
                    }
                }
                HistoryItem::AssistantMessage { text, phase, .. } => {
                    self.close_stretch(now);
                    let voice = Voice::from_phase(phase.as_deref());
                    self.push(Block::Assistant(clean(text), voice), true);
                }
                HistoryItem::ToolCall {
                    call_id, name, arguments, ..
                } => {
                    if name == "ask" {
                        ask_calls.insert(call_id.as_str());
                        continue;
                    }
                    let step = activity::step_from_call(name, arguments, now);
                    pending_calls.insert(call_id, self.add_step(step));
                }
                HistoryItem::ToolOutput { call_id, output, .. } => {
                    if ask_calls.remove(call_id.as_str()) {
                        // Legacy blocking-ask logs stored the Q&A summary directly in ToolOutput.
                        let trimmed = output.trim();
                        if trimmed.starts_with("Question sent to the user")
                            || trimmed.starts_with("Error:")
                        {
                            continue;
                        }
                        self.close_stretch(now);
                        let (entries, outcome) = if trimmed.starts_with("The user dismissed") {
                            (Vec::new(), QuestionOutcome::Skipped)
                        } else {
                            let entries: Vec<_> = trimmed.lines().filter_map(|l| {
                                let (k, v) = l.split_once(": ")?;
                                Some(QuestionEntry { header: None, question: clean(k), answer: clean(v) })
                            }).collect();
                            if entries.is_empty() {
                                continue;
                            }
                            (entries, QuestionOutcome::Answered)
                        };
                        self.push(Block::Question { entries, outcome }, true);
                        continue;
                    }
                    let Some(at) = pending_calls.remove(call_id) else { continue };
                    let step = step_at(&mut self.items, at);
                    let (header, body) = output.split_once('\n').unwrap_or((output, ""));
                    if step.command.is_some() {
                        // The engine prefixes foreground shell output with `exit N · 0.1s` (and ` · #id`).
                        // A missing result or a background notification isn't a passing check.
                        let mut parts = header.split(" · ");
                        let status = parts.next().unwrap_or(header);
                        let dur_str = parts.next();
                        if let Some(ms) = dur_str.and_then(parse_restored_duration_ms) {
                            step.restored_run_ms = Some(ms);
                        }
                        step.outcome = if status == "exit 0" {
                            Outcome::Ok
                        } else if status.starts_with("exit ") || status == "killed by a signal" {
                            step.error_hint = activity::error_hint_line(body);
                            Outcome::Failed(one_line(status, 60))
                        } else if let Some(error) = header.strip_prefix("Error: ") {
                            step.error_hint = activity::error_hint_line(output);
                            Outcome::Failed(one_line(error, 60))
                        } else {
                            Outcome::Unknown
                        };
                    } else if let Some(error) = header.strip_prefix("Error: ").or_else(|| {
                        header.strip_prefix("Patch failed:").filter(|_| step.kind() == StepKind::Edit)
                    }) {
                        step.outcome = Outcome::Failed(one_line(error, 60));
                        step.error_hint = activity::error_hint_line(output);
                    } else if step.kind() == StepKind::Edit {
                        let paths = activity::edited_paths(output);
                        if !paths.is_empty() {
                            if step.targets.is_empty() {
                                step.targets.extend(paths.iter().map(|p| activity::file_name(p)));
                            }
                            step.paths = paths;
                        }
                        step.diffstat = activity::edit_diffstat(output);
                        step.outcome = Outcome::Ok;
                    }
                }
                _ => {}
            }
        }
        self.close_stretch(now);
        self.promote_final_answer();
        self.rev += 1;
        images
    }

    /// Seed the subagent dock/tree with non-closed subagents re-attached during `/resume`.
    pub fn restore_subagents(&mut self, children: &[chicken_core::engine::RestoredSubagent]) {
        for c in children {
            let mut view = AgentView::new(&c.activity_id, &c.task);
            view.session_id = Some(c.session_id.clone());
            view.name = c.name.clone();
            view.session.restore(&c.history);
            if c.tokens > 0 {
                view.session.usage = Some(chicken_core::types::TokenUsage {
                    input_tokens: c.tokens,
                    ..Default::default()
                });
            }
            view.session.restore_subagents(&c.children);
            self.agents.insert(c.activity_id.clone(), view);
        }
        if !children.is_empty() {
            self.rev += 1;
        }
    }
}

/// Parse recorded shell duration strings like `2.4s`, `14s`, or `450ms` back to milliseconds.
fn parse_restored_duration_ms(s: &str) -> Option<u64> {
    let s = s.trim();
    if let Some(ms) = s.strip_suffix("ms") {
        return ms.trim().parse::<u64>().ok();
    }
    if let Some(secs) = s.strip_suffix('s') {
        let val = secs.trim().parse::<f64>().ok()?;
        if val.is_finite() && val >= 0.0 {
            return Some((val * 1000.0).round() as u64);
        }
    }
    None
}
