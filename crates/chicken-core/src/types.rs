use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::PathBuf;

pub const DEFAULT_MODEL: &str = "gpt-6.3-astra";
pub const DEFAULT_CONTEXT_WINDOW: u64 = 272_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
    Xhigh,
    Max,
    /// Codex: "maximum reasoning with automatic task delegation". Not every model has it.
    Ultra,
    /// Codex: "keep working on long-running tasks". Not every model has it.
    Persistent,
}

impl ReasoningEffort {
    pub fn as_wire(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
            Self::Ultra => "ultra",
            Self::Persistent => "persistent",
        }
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" | "l" => Some(Self::Low),
            "medium" | "med" | "m" => Some(Self::Medium),
            "high" | "h" => Some(Self::High),
            "xhigh" | "xh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            "ultra" => Some(Self::Ultra),
            "persistent" => Some(Self::Persistent),
            _ => None,
        }
    }

    pub fn cycle_next(&self) -> Self {
        match self {
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::Xhigh,
            Self::Xhigh => Self::Max,
            Self::Max | Self::Ultra | Self::Persistent => Self::Low,
        }
    }

    /// Whether the Responses API accepts this as `reasoning.effort`. Verified live 2026-12-29:
    /// `ultra` and `persistent` are rejected (`invalid_enum_value`; supported: none, minimal,
    /// low, medium, high, xhigh, max). In Codex they are harness modes (multi-agent delegation;
    /// a long "persistent mode" prompt with deadlines), which chicken does not imitate.
    pub fn is_api_level(&self) -> bool {
        !matches!(self, Self::Ultra | Self::Persistent)
    }

    /// The next level among those a model supports, wrapping around.
    pub fn cycle_within(&self, allowed: &[ReasoningEffort]) -> Self {
        match allowed.iter().position(|e| e == self) {
            Some(i) => allowed[(i + 1) % allowed.len()],
            None => allowed.first().copied().unwrap_or(self.cycle_next()),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningSummaryMode {
    Auto,
    Detailed,
    Off,
}

impl ReasoningSummaryMode {
    pub fn as_wire(&self) -> Option<&'static str> {
        match self {
            Self::Auto => Some("auto"),
            Self::Detailed => Some("detailed"),
            Self::Off => None,
        }
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "detailed" | "detail" => Some(Self::Detailed),
            "off" | "none" => Some(Self::Off),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub path: String,
    pub mime_type: String,
    pub data_base64: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

/// A recorded voice note sent to the model as native audio input.
///
/// Persistence: in memory (and on the wire) `data_base64` always holds the audio bytes.
/// `SessionStore::append_history` writes the WAV under the session `attachments/` dir and
/// records the event with `data_base64` left empty and `path` set, so `events.jsonl` never
/// carries the base64. `SessionStore::load_history` reads the file back to restore it, so a
/// resumed thread replays byte-identical audio (keeps the cached prefix stable).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AudioAttachment {
    /// Container format as the Responses API names it, e.g. `"wav"`.
    pub format: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub data_base64: String,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<PathBuf>,
}

impl AudioAttachment {
    /// `0:12`-style duration for chips and transcripts.
    pub fn duration_label(&self) -> String {
        let secs = self.duration_ms / 1000;
        format!("{}:{:02}", secs / 60, secs % 60)
    }

    /// The Responses `input` content part for this clip.
    ///
    /// Verified live on 2026-12-29: the Codex backend wants a data URL in `audio_url`; the
    /// Chat Completions shape (`input_audio: {data, format}`) is rejected.
    pub fn to_content_part(&self) -> Value {
        if self.data_base64.is_empty() {
            // The bytes were lost (attachment file deleted). Keep the turn's shape readable.
            let where_ = self
                .path
                .as_ref()
                .map(|p| format!(" {}", p.display()))
                .unwrap_or_default();
            return serde_json::json!({
                "type": "input_text",
                "text": format!("[audio {} unavailable:{where_}]", self.duration_label())
            });
        }
        serde_json::json!({
            "type": "input_audio",
            "audio_url": format!("data:audio/{};base64,{}", self.format, self.data_base64)
        })
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
    pub reasoning_output_tokens: u64,
    pub total_tokens: u64,
    /// From sending the request (over SSE: from its response headers) to the first output
    /// item, reasoning included. 0 when unknown.
    #[serde(default)]
    pub first_output_ms: u64,
    /// From the first output item to `response.completed`: the time spent generating
    /// `output_tokens`. 0 when unknown.
    #[serde(default)]
    pub generation_ms: u64,
}

impl TokenUsage {
    /// Output tokens per second while generating, if this response was timed.
    pub fn output_rate(&self) -> Option<f64> {
        (self.generation_ms > 0 && self.output_tokens > 0)
            .then_some(self.output_tokens as f64 * 1000.0 / self.generation_ms as f64)
    }

    pub fn cache_hit_ratio(&self) -> f64 {
        if self.input_tokens == 0 {
            0.0
        } else {
            self.cached_input_tokens as f64 / self.input_tokens as f64
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WireToolCall {
    pub id: String,
    pub call_id: String,
    pub name: String,
    pub is_custom: bool,
    pub arguments: String,
}

/// Who supplied a user-role input. Local history only: the model must see the same
/// message on replay, including notifications that don't belong in the chat window.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UserSource {
    #[default]
    Legacy,
    Human,
    Wakeup,
    Context,
    Interrupted,
    Recovery,
}

impl UserSource {
    fn is_legacy(&self) -> bool {
        *self == Self::Legacy
    }
}

/// Items stored in durable conversation history (strictly Responses API wire-compatible).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HistoryItem {
    Developer {
        text: String,
    },
    AdditionalTools {
        tools: Vec<Value>,
    },
    User {
        #[serde(default, skip_serializing_if = "UserSource::is_legacy")]
        source: UserSource,
        text: String,
        #[serde(default)]
        images: Vec<ImageAttachment>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        audio: Vec<AudioAttachment>,
        /// Structured Q&A responses persisted for `/resume` rendering (ignored on the wire).
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        questions: Vec<QuestionResponse>,
    },
    Reasoning {
        id: String,
        #[serde(default)]
        summary: Vec<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<String>,
    },
    AssistantMessage {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        phase: Option<String>,
        text: String,
    },
    ToolCall {
        id: String,
        call_id: String,
        name: String,
        is_custom: bool,
        arguments: String,
    },
    ToolOutput {
        call_id: String,
        is_custom: bool,
        output: String,
        #[serde(default)]
        images: Vec<ImageAttachment>,
    },
    /// The server's opaque summary of everything before it (written by the model when asked
    /// with `CompactionTrigger`). Replayed as-is; new items may follow it.
    Compaction {
        id: String,
        encrypted_content: String,
    },
    /// Appended to a request's input to ask for a `Compaction` instead of a normal reply.
    /// Never stored in history.
    CompactionTrigger,
}

impl HistoryItem {
    pub(crate) fn notice(source: UserSource, text: String) -> Self {
        Self::User {
            source,
            text,
            images: Vec::new(),
            audio: Vec::new(),
            questions: Vec::new(),
        }
    }

    pub(crate) fn wakeup(text: String, questions: Vec<QuestionResponse>) -> Self {
        Self::User {
            source: UserSource::Wakeup,
            text,
            images: Vec::new(),
            audio: Vec::new(),
            questions,
        }
    }

    /// Convert into an exact OpenAI Responses API `input` element obeying all GPT-6.2+/6.3 rules:
    /// - Replays `status: "completed"` on every historical tool call (prevents `prefix_mismatch` #12367)
    /// - Preserves `fc_*` / `ctc_*` IDs (<= 64 chars)
    /// - Preserves `rs_*` encrypted reasoning verbatim
    /// - Preserves `phase` (`commentary` / `final_answer`) on assistant messages
    pub fn to_wire_value(&self) -> Value {
        match self {
            HistoryItem::Compaction { id, encrypted_content } => serde_json::json!({
                "type": "compaction",
                "id": id,
                "encrypted_content": encrypted_content
            }),
            HistoryItem::CompactionTrigger => serde_json::json!({ "type": "compaction_trigger" }),
            HistoryItem::Developer { text } => serde_json::json!({
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": text }]
            }),
            HistoryItem::AdditionalTools { tools } => serde_json::json!({
                "type": "additional_tools",
                "role": "developer",
                "tools": tools
            }),
            HistoryItem::User {
                text,
                images,
                audio,
                ..
            } => {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(serde_json::json!({
                        "type": "input_text",
                        "text": text
                    }));
                }
                for img in images {
                    content.push(serde_json::json!({
                        "type": "input_image",
                        "image_url": format!("data:{};base64,{}", img.mime_type, img.data_base64),
                        "detail": "auto"
                    }));
                }
                content.extend(audio.iter().map(AudioAttachment::to_content_part));
                serde_json::json!({
                    "type": "message",
                    "role": "user",
                    "content": content
                })
            }
            HistoryItem::Reasoning {
                id,
                summary,
                encrypted_content,
            } => {
                let mut map = serde_json::Map::new();
                map.insert("type".into(), Value::String("reasoning".into()));
                map.insert("id".into(), Value::String(id.clone()));
                let summary_vals: Vec<Value> = summary
                    .iter()
                    .map(|s| serde_json::json!({ "type": "summary_text", "text": s }))
                    .collect();
                map.insert("summary".into(), Value::Array(summary_vals));
                if let Some(enc) = encrypted_content {
                    map.insert("encrypted_content".into(), Value::String(enc.clone()));
                }
                Value::Object(map)
            }
            HistoryItem::AssistantMessage { id, phase, text } => {
                let mut map = serde_json::Map::new();
                map.insert("type".into(), Value::String("message".into()));
                if let Some(id) = id {
                    map.insert("id".into(), Value::String(id.clone()));
                }
                map.insert("role".into(), Value::String("assistant".into()));
                map.insert("status".into(), Value::String("completed".into()));
                if let Some(phase) = phase {
                    map.insert("phase".into(), Value::String(phase.clone()));
                }
                map.insert(
                    "content".into(),
                    serde_json::json!([{
                        "type": "output_text",
                        "text": text,
                        "annotations": []
                    }]),
                );
                Value::Object(map)
            }
            HistoryItem::ToolCall {
                id,
                call_id,
                name,
                is_custom,
                arguments,
            } => {
                let normalized_id = normalize_tool_item_id(id, *is_custom);
                let normalized_call_id = clamp_id(call_id);
                if *is_custom {
                    serde_json::json!({
                        "type": "custom_tool_call",
                        "id": normalized_id,
                        "call_id": normalized_call_id,
                        "name": name,
                        "input": arguments,
                        "status": "completed"
                    })
                } else {
                    serde_json::json!({
                        "type": "function_call",
                        "id": normalized_id,
                        "call_id": normalized_call_id,
                        "name": name,
                        "arguments": arguments,
                        "status": "completed"
                    })
                }
            }
            HistoryItem::ToolOutput {
                call_id,
                is_custom,
                output,
                images,
            } => {
                let normalized_call_id = clamp_id(call_id);
                let out_val = if images.is_empty() {
                    Value::String(output.clone())
                } else {
                    let mut parts = vec![serde_json::json!({
                        "type": "input_text",
                        "text": output
                    })];
                    for img in images {
                        parts.push(serde_json::json!({
                            "type": "input_image",
                            "image_url": format!("data:{};base64,{}", img.mime_type, img.data_base64),
                            "detail": "auto"
                        }));
                    }
                    Value::Array(parts)
                };
                if *is_custom {
                    serde_json::json!({
                        "type": "custom_tool_call_output",
                        "call_id": normalized_call_id,
                        "output": out_val
                    })
                } else {
                    serde_json::json!({
                        "type": "function_call_output",
                        "call_id": normalized_call_id,
                        "output": out_val
                    })
                }
            }
        }
    }
}

pub fn clamp_id(id: &str) -> String {
    if id.len() <= 64 {
        id.to_string()
    } else {
        id[..id.floor_char_boundary(64)].to_string()
    }
}

pub fn normalize_tool_item_id(id: &str, is_custom: bool) -> String {
    let prefix = if is_custom { "ctc_" } else { "fc_" };
    let clean = if id.starts_with(prefix) {
        id.to_string()
    } else {
        let stripped = id.trim_start_matches("fc_").trim_start_matches("ctc_");
        format!("{prefix}{stripped}")
    };
    clamp_id(&clean)
}

/// Semantic UI / telemetry events emitted by the engine and tool broker.
/// Separates raw execution from human-facing timeline presentation. Serializable so a
/// frontend can record and replay sessions without a model.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    TurnStarted {
        turn_id: u64,
    },
    /// The model started emitting a tool call (before its input is complete).
    ToolCallStarted {
        call_id: String,
        name: String,
    },
    /// Streamed tool input (JSON args or freeform code/patch text).
    ToolInputDelta {
        call_id: String,
        delta: String,
    },
    /// A model request went out; until something streams back, the model is just waiting.
    ModelRequestStarted {
        /// Counts model calls within this engine, across turns.
        model_call: u64,
    },
    /// The stream went quiet for a while (`waiting: true`) or resumed (`waiting: false`).
    ModelWaiting {
        waiting: bool,
    },
    /// Reasoning began and ended. Usually under a second for Astra, often with no summary.
    ReasoningStarted {
        item_id: String,
    },
    ReasoningDone {
        item_id: String,
    },
    ReasoningSummaryDelta {
        item_id: String,
        delta: String,
    },
    ReasoningSummaryDone {
        item_id: String,
        full: String,
    },
    TextDelta {
        phase: Option<String>,
        delta: String,
    },
    TextDone {
        phase: Option<String>,
        full: String,
    },
    ToolActivityStarted {
        activity_id: String,
        /// The model's tool call this belongs to; for operations inside a `code` program,
        /// that program's call. `None` for work with no call (e.g. a user handoff).
        #[serde(default)]
        call_id: Option<String>,
        category: ActivityCategory,
        label: String,
        target: Option<String>,
        from_code_mode: bool,
    },
    ToolActivityFinished {
        activity_id: String,
        /// The model's tool call this belongs to; for operations inside a `code` program,
        /// that program's call. `None` for work with no call (e.g. a user handoff).
        #[serde(default)]
        call_id: Option<String>,
        category: ActivityCategory,
        settled_label: String,
        detail: String,
        duration_ms: u64,
        ok: bool,
        from_code_mode: bool,
    },
    /// Throttled rolling tail of stdout/stderr from a running foreground command.
    ToolOutputTail {
        activity_id: String,
        #[serde(default)]
        call_id: Option<String>,
        lines: Vec<String>,
    },
    CodeBlockExecuted {
        /// The `code` tool call that ran this program.
        #[serde(default)]
        call_id: Option<String>,
        code: String,
        output_preview: String,
        duration_ms: u64,
        ok: bool,
    },
    ImageDisplayed {
        image: ImageAttachment,
        caption: String,
    },
    /// A command outlived its foreground window and keeps running as a job.
    BackgroundJobStarted {
        job_id: String,
        command: String,
        log_path: String,
    },
    BackgroundJobCompleted {
        job_id: String,
        command: String,
        exit_code: Option<i32>,
        duration_ms: u64,
    },
    SteerInjected {
        text: String,
    },
    /// A `message` sent successfully, including from inside a `code` program.
    MessageSent {
        to: String,
        text: String,
    },
    /// A subagent started under the parent's `Agent` activity. Its thread can be resumed by
    /// `session_id` once it has finished; while it runs, `EngineHandle::steer_agent` and
    /// `stop_agent` reach it by `activity_id`.
    SubagentSpawned {
        activity_id: String,
        session_id: String,
        prompt: String,
        /// How models address it with `message`, e.g. `agent-1`.
        name: String,
    },
    /// These settings were sent with a model request. A change made with
    /// `EngineHandle::update_settings` is pending until this arrives.
    SettingsApplied {
        effort: ReasoningEffort,
        summary_mode: ReasoningSummaryMode,
        fast: bool,
    },
    /// An event from a subagent, attributed to the parent's `Agent` activity that started it.
    /// Nested subagents nest this wrapper.
    Subagent {
        activity_id: String,
        event: Box<AgentEvent>,
    },
    UsageUpdated {
        usage: TokenUsage,
        cache_drop_warning: Option<String>,
    },
    /// A compaction request went out: in the background (the model keeps working), or in the
    /// foreground (the next request waits for it).
    CompactionStarted {
        background: bool,
    },
    /// The context was replaced by a compaction, the verbatim tail since its snapshot, and
    /// harness facts. Continues in a new session file.
    Compacted {
        new_session_id: String,
        prev_transcript_path: String,
        /// How long the model waited for it (0 when a background summary was ready).
        waited_ms: u64,
        tokens_before: u64,
    },
    /// The model a request went out on: sent for the first request and after every switch.
    ModelApplied {
        model: String,
        context_window: u64,
    },
    /// The local credential fence toggled mid-session (`/yolo on|off`).
    FenceChanged {
        yolo: bool,
    },
    /// The next request would pass the context ceiling, so the turn stopped before sending.
    ContextFull {
        estimated_tokens: u64,
        ceiling: u64,
    },
    HandoffTriggered {
        new_session_id: String,
        prev_transcript_path: String,
    },
    /// The model asked the user one or more structured multiple-choice questions.
    QuestionRequested {
        id: String,
        questions: Vec<QuestionSpec>,
    },
    /// The user answered (or skipped) a pending question.
    QuestionAnswered {
        id: String,
        response: QuestionResponse,
    },
    /// Active recurring loops on this thread changed (added, fired, or cancelled).
    LoopsUpdated {
        loops: Vec<crate::loops::LoopSnapshot>,
    },
    TurnFinished {
        elapsed_ms: u64,
        summary: String,
        cancelled: bool,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionSpec {
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    #[serde(default)]
    pub multi_select: bool,
    pub options: Vec<QuestionOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    pub question: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub selected: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub other: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionResponse {
    pub answers: Vec<QuestionAnswer>,
    #[serde(default)]
    pub cancelled: bool,
    #[serde(default)]
    pub timed_out: bool,
}

impl QuestionResponse {
    /// Compact plain-text summary returned to the model.
    pub fn format_for_model(&self) -> String {
        if self.timed_out {
            return "The user did not answer.".into();
        }
        if self.cancelled {
            return "The user dismissed the question without answering.".into();
        }
        let mut lines = Vec::with_capacity(self.answers.len());
        for a in &self.answers {
            let key = a.header.as_deref().unwrap_or(&a.question);
            let mut vals = a.selected.clone();
            if let Some(other) = &a.other
                && !other.trim().is_empty()
            {
                vals.push(other.trim().to_owned());
            }
            let val = if vals.is_empty() {
                "(no selection)".to_owned()
            } else {
                vals.join(", ")
            };
            lines.push(format!("{key}: {val}"));
        }
        lines.join("\n")
    }
}

/// Parse flexible JSON (`[{question, header?, multi_select?, options: [string | {label, description?}]}]`)
/// into validated `QuestionSpec`s.
pub fn parse_questions_value(val: &serde_json::Value) -> anyhow::Result<Vec<QuestionSpec>> {
    let arr = if let Some(a) = val.as_array() {
        a
    } else if let Some(a) = val.get("questions").and_then(|v| v.as_array()) {
        a
    } else if val.is_object() && val.get("question").is_some() {
        return parse_questions_value(&serde_json::Value::Array(vec![val.clone()]));
    } else {
        anyhow::bail!("ask needs a non-empty `questions` array");
    };
    if arr.is_empty() {
        anyhow::bail!("ask needs at least one question");
    }
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let question = item
            .get("question")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow::anyhow!("question #{} is missing a `question` string", idx + 1))?
            .to_owned();
        let header = item
            .get("header")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let multi_select = item
            .get("multi_select")
            .or_else(|| item.get("is_multi_select"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let raw_opts = item
            .get("options")
            .and_then(|v| v.as_array())
            .ok_or_else(|| anyhow::anyhow!("question #{} is missing an `options` array", idx + 1))?;
        let mut options = Vec::with_capacity(raw_opts.len());
        for opt in raw_opts {
            if let Some(s) = opt.as_str() {
                let label = s.trim();
                if !label.is_empty() {
                    options.push(QuestionOption {
                        label: label.to_owned(),
                        description: None,
                    });
                }
            } else if let Some(obj) = opt.as_object() {
                let Some(label) = obj
                    .get("label")
                    .or_else(|| obj.get("title"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let description = obj
                    .get("description")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                options.push(QuestionOption {
                    label: label.to_owned(),
                    description,
                });
            }
        }
        if options.is_empty() {
            anyhow::bail!("question #{} needs at least one option", idx + 1);
        }
        out.push(QuestionSpec {
            question,
            header,
            multi_select,
            options,
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActivityCategory {
    Read,
    Search,
    Edit,
    Write,
    Bash,
    Mcp,
    Agent,
    Code,
    Jobs,
    Handoff,
}

#[cfg(test)]
mod audio_tests {
    use super::*;

    #[test]
    fn user_audio_wire_shape() {
        let item = HistoryItem::User {
            source: UserSource::Human,
            text: "what do you hear?".into(),
            images: vec![],
            audio: vec![AudioAttachment {
                format: "wav".into(),
                data_base64: "UklGRg==".into(),
                duration_ms: 12_400,
                path: Some("/tmp/a.wav".into()),
            }],
            questions: vec![],
        };
        assert_eq!(
            item.to_wire_value(),
            serde_json::json!({
                "type": "message",
                "role": "user",
                "content": [
                    { "type": "input_text", "text": "what do you hear?" },
                    { "type": "input_audio", "audio_url": "data:audio/wav;base64,UklGRg==" }
                ]
            })
        );
    }

    #[test]
    fn old_user_items_still_load() {
        let item: HistoryItem =
            serde_json::from_str(r#"{"kind":"user","text":"hi","images":[]}"#).unwrap();
        assert!(matches!(&item, HistoryItem::User { source: UserSource::Legacy, audio, .. } if audio.is_empty()));
        let back = serde_json::to_string(&item).unwrap();
        assert_eq!(back, r#"{"kind":"user","text":"hi","images":[]}"#);
    }

    #[test]
    fn missing_audio_bytes_become_text() {
        let a = AudioAttachment {
            format: "wav".into(),
            duration_ms: 72_000,
            ..Default::default()
        };
        assert_eq!(a.duration_label(), "1:12");
        assert_eq!(a.to_content_part()["type"], "input_text");
    }
}
