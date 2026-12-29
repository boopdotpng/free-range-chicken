//! A scripted stand-in for the model, for offline tests and UI development.
//!
//! Each model call pops the next scripted response and streams it as real `WireEvent`s
//! (text deltas, tool calls that become ready one at a time, then `Completed`), so the engine,
//! tools and any frontend run exactly as they would against the backend.

use crate::types::{HistoryItem, TokenUsage, WireToolCall};
use crate::wire::{ModelClient, RequestConfig, TurnOutput, WireEvent};
use anyhow::Result;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

#[derive(Debug, Clone)]
pub enum Step {
    Reasoning(String),
    Text(String),
    /// A function tool call with JSON arguments.
    Call {
        name: String,
        args: String,
    },
    /// A freeform (custom) tool call, e.g. `code` or `edit`.
    Custom {
        name: String,
        input: String,
    },
    /// Pause mid-stream (lets tests cancel or steer while "the model is typing").
    Sleep(u64),
    /// Keep a response open until a test has observed a specific event.
    Wait(Arc<tokio::sync::Notify>),
}

pub fn text(s: &str) -> Step {
    Step::Text(s.into())
}
pub fn call(name: &str, args: serde_json::Value) -> Step {
    Step::Call {
        name: name.into(),
        args: args.to_string(),
    }
}
pub fn code(js: &str) -> Step {
    Step::Custom {
        name: "code".into(),
        input: js.into(),
    }
}
pub fn edit(patch: &str) -> Step {
    Step::Custom {
        name: "edit".into(),
        input: patch.into(),
    }
}

struct Inner {
    /// Each response may be routed: it only answers a conversation whose first user message
    /// contains the key (how tests tell concurrent subagents apart).
    responses: std::sync::Mutex<VecDeque<(Option<String>, Vec<Step>)>>,
    requests: std::sync::Mutex<Vec<Vec<HistoryItem>>>,
    seq: AtomicU64,
    token_delay: Duration,
    /// Histories sent with a `CompactionTrigger` (answered without using the script).
    compactions: std::sync::Mutex<Vec<Vec<HistoryItem>>>,
    compaction_delay_ms: AtomicU64,
}

/// Clones (and forks, for subagents) share one response queue and one request log.
#[derive(Clone)]
pub struct ScriptedModel {
    inner: Arc<Inner>,
}

impl ScriptedModel {
    pub fn new(responses: Vec<Vec<Step>>) -> Self {
        Self {
            inner: Arc::new(Inner {
                responses: std::sync::Mutex::new(responses.into_iter().map(|r| (None, r)).collect()),
                requests: std::sync::Mutex::new(Vec::new()),
                seq: AtomicU64::new(1),
                token_delay: Duration::from_millis(0),
                compactions: std::sync::Mutex::new(Vec::new()),
                compaction_delay_ms: AtomicU64::new(0),
            }),
        }
    }

    /// Stream prose and tool inputs in small chunks with this delay between them (for UI work).
    pub fn with_token_delay(responses: Vec<Vec<Step>>, delay: Duration) -> Self {
        let m = Self::new(responses);
        Self {
            inner: Arc::new(Inner {
                responses: std::sync::Mutex::new(std::mem::take(
                    &mut *m.inner.responses.lock().unwrap(),
                )),
                requests: std::sync::Mutex::new(Vec::new()),
                seq: AtomicU64::new(1),
                token_delay: delay,
                compactions: std::sync::Mutex::new(Vec::new()),
                compaction_delay_ms: AtomicU64::new(0),
            }),
        }
    }

    /// Responses that each answer only the conversation whose first user message contains its
    /// key, in order per key. Unkeyed (`""`) responses answer anyone.
    pub fn routed(responses: Vec<(&str, Vec<Step>)>) -> Self {
        let m = Self::new(Vec::new());
        *m.inner.responses.lock().unwrap() = responses
            .into_iter()
            .map(|(k, r)| ((!k.is_empty()).then(|| k.to_string()), r))
            .collect();
        m
    }

    pub fn push_response(&self, steps: Vec<Step>) {
        self.inner.responses.lock().unwrap().push_back((None, steps));
    }

    /// Histories that were compacted, in order (each ends with the trigger).
    pub fn compactions(&self) -> Vec<Vec<HistoryItem>> {
        self.inner.compactions.lock().unwrap().clone()
    }

    /// How long a compaction takes to come back.
    pub fn set_compaction_delay(&self, d: Duration) {
        self.inner.compaction_delay_ms.store(d.as_millis() as u64, Ordering::SeqCst);
    }

    /// Full history sent on each model call, in order.
    pub fn requests(&self) -> Vec<Vec<HistoryItem>> {
        self.inner.requests.lock().unwrap().clone()
    }

    fn next_id(&self, prefix: &str) -> String {
        format!("{prefix}_{}", self.inner.seq.fetch_add(1, Ordering::SeqCst))
    }
}

fn is_cancelled(rx: &watch::Receiver<bool>) -> bool {
    *rx.borrow()
}

#[async_trait::async_trait]
impl ModelClient for ScriptedModel {
    async fn stream_turn(
        &self,
        _cfg: &RequestConfig,
        history: &[HistoryItem],
        event_tx: mpsc::UnboundedSender<WireEvent>,
        cancel_rx: watch::Receiver<bool>,
    ) -> Result<TurnOutput> {
        if matches!(history.last(), Some(HistoryItem::CompactionTrigger)) {
            self.inner.compactions.lock().unwrap().push(history.to_vec());
            let ms = self.inner.compaction_delay_ms.load(Ordering::SeqCst);
            if ms > 0 {
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
                    _ = crate::wire::wait_cancelled(cancel_rx.clone()) => return Ok(TurnOutput::cancelled(Vec::new())),
                }
            }
            let item = HistoryItem::Compaction {
                id: self.next_id("cmp"),
                encrypted_content: format!("SUMMARY of {} items", history.len() - 1),
            };
            let usage = TokenUsage { output_tokens: 100, ..Default::default() };
            return Ok(TurnOutput {
                response_id: None,
                items: vec![item],
                usage,
                cache_drop_warning: None,
                cancelled: false,
            });
        }
        self.inner.requests.lock().unwrap().push(history.to_vec());
        let first_user = history.iter().find_map(|h| match h {
            HistoryItem::User { source, text, .. }
                if *source != crate::types::UserSource::Context =>
            {
                Some(text.clone())
            }
            _ => None,
        });
        let steps = {
            let mut queue = self.inner.responses.lock().unwrap();
            let pos = queue.iter().position(|(key, _)| match key {
                None => true,
                Some(k) => first_user.as_deref().is_some_and(|t| t.contains(k.as_str())),
            });
            pos.and_then(|p| queue.remove(p)).map(|(_, r)| r)
        }
        .unwrap_or_else(|| vec![Step::Text("(script exhausted)".into())]);

        let mut items = Vec::new();
        let mut steps = steps.into_iter();
        while let Some(step) = steps.next() {
            if is_cancelled(&cancel_rx) {
                return Ok(TurnOutput::cancelled(items));
            }
            match step {
                Step::Wait(gate) => {
                    tokio::select! {
                        _ = gate.notified() => {}
                        _ = crate::wire::wait_cancelled(cancel_rx.clone()) => return Ok(TurnOutput::cancelled(items)),
                    }
                }
                Step::Sleep(ms) => {
                    let mut rx = cancel_rx.clone();
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
                        _ = rx.wait_for(|c| *c) => return Ok(TurnOutput::cancelled(items)),
                    }
                }
                Step::Reasoning(s) => {
                    let id = self.next_id("rs");
                    let _ = event_tx.send(WireEvent::ReasoningStarted { item_id: id.clone() });
                    let _ = event_tx.send(WireEvent::ReasoningSummaryDelta {
                        item_id: id.clone(),
                        delta: s.clone(),
                    });
                    let _ = event_tx.send(WireEvent::ReasoningSummaryDone {
                        item_id: id.clone(),
                        full: s.clone(),
                    });
                    let _ = event_tx.send(WireEvent::ReasoningDone { item_id: id.clone() });
                    items.push(HistoryItem::Reasoning {
                        id,
                        summary: vec![s],
                        encrypted_content: Some("scripted".into()),
                    });
                }
                Step::Text(s) => {
                    let id = self.next_id("msg");
                    let has_tool = steps
                        .as_slice()
                        .iter()
                        .any(|step| matches!(step, Step::Call { .. } | Step::Custom { .. }));
                    let phase = Some(
                        if has_tool {
                            "commentary"
                        } else {
                            "final_answer"
                        }
                        .to_string(),
                    );
                    let chunks: Vec<String> = if self.inner.token_delay.is_zero() {
                        vec![s.clone()]
                    } else {
                        s.split_inclusive(' ').map(str::to_string).collect()
                    };
                    for c in chunks {
                        let _ = event_tx.send(WireEvent::TextDelta {
                            item_id: id.clone(),
                            phase: phase.clone(),
                            delta: c,
                        });
                        if !self.inner.token_delay.is_zero() {
                            tokio::select! {
                                _ = tokio::time::sleep(self.inner.token_delay) => {}
                                _ = crate::wire::wait_cancelled(cancel_rx.clone()) => return Ok(TurnOutput::cancelled(items)),
                            }
                        }
                    }
                    let _ = event_tx.send(WireEvent::TextDone {
                        item_id: id.clone(),
                        phase: phase.clone(),
                        full: s.clone(),
                    });
                    items.push(HistoryItem::AssistantMessage {
                        id: Some(id),
                        phase,
                        text: s,
                    });
                }
                Step::Call { name, args } | Step::Custom { name, input: args } => {
                    let is_custom =
                        !args.trim_start().starts_with('{') || name == "code" || name == "edit";
                    let id = self.next_id(if is_custom { "ctc" } else { "fc" });
                    let call_id = self.next_id("call");
                    let _ = event_tx.send(WireEvent::ToolCallStarted {
                        id: id.clone(),
                        call_id: call_id.clone(),
                        name: name.clone(),
                        is_custom,
                    });
                    // Approximate a few bytes per token without splitting UTF-8. Undelayed
                    // fixtures still emit one delta, including for an empty argument.
                    let delay = self.inner.token_delay;
                    let mut rest = args.as_str();
                    loop {
                        let end = if delay.is_zero() {
                            rest.len()
                        } else {
                            rest.ceil_char_boundary(4)
                        };
                        let _ = event_tx.send(WireEvent::ToolCallArgsDelta {
                            item_id: id.clone(),
                            delta: rest[..end].to_owned(),
                        });
                        rest = &rest[end..];
                        if rest.is_empty() {
                            break;
                        }
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            _ = crate::wire::wait_cancelled(cancel_rx.clone()) => return Ok(TurnOutput::cancelled(items)),
                        }
                    }
                    let tc = WireToolCall {
                        id: id.clone(),
                        call_id: call_id.clone(),
                        name: name.clone(),
                        is_custom,
                        arguments: args.clone(),
                    };
                    items.push(HistoryItem::ToolCall {
                        id,
                        call_id,
                        name,
                        is_custom,
                        arguments: args,
                    });
                    let _ = event_tx.send(WireEvent::ToolCallReady(tc));
                }
            }
            tokio::task::yield_now().await;
        }

        let input_tokens: u64 = history
            .iter()
            .map(|h| h.to_wire_value().to_string().len() as u64 / 4)
            .sum();
        let usage = TokenUsage {
            input_tokens,
            cached_input_tokens: input_tokens.saturating_sub(200),
            output_tokens: 50,
            reasoning_output_tokens: 0,
            total_tokens: input_tokens + 50,
            ..Default::default()
        };
        let _ = event_tx.send(WireEvent::Completed {
            response_id: Some(self.next_id("resp")),
            items: items.clone(),
            usage: usage.clone(),
            cache_drop_warning: None,
        });
        Ok(TurnOutput {
            response_id: None,
            items,
            usage,
            cache_drop_warning: None,
            cancelled: false,
        })
    }

    fn fork(&self) -> Arc<dyn ModelClient> {
        Arc::new(self.clone())
    }
}
