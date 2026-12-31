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
}

impl ReasoningEffort {
    /// All reasoning levels accepted by the Responses API, lowest to highest.
    pub const API_LEVELS: [Self; 5] = [
        Self::Low,
        Self::Medium,
        Self::High,
        Self::Xhigh,
        Self::Max,
    ];

    pub fn as_wire(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn from_str_loose(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "low" | "l" => Some(Self::Low),
            "medium" | "med" | "m" => Some(Self::Medium),
            "high" | "h" => Some(Self::High),
            "xhigh" | "xh" => Some(Self::Xhigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    pub fn cycle_next(&self) -> Self {
        match self {
            Self::Low => Self::Medium,
            Self::Medium => Self::High,
            Self::High => Self::Xhigh,
            Self::Xhigh => Self::Max,
            Self::Max => Self::Low,
        }
    }

    /// All variants of [`ReasoningEffort`] are valid Responses API levels.
    pub fn is_api_level(&self) -> bool {
        true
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

impl ImageAttachment {
    pub fn to_content_part(&self) -> Value {
        serde_json::json!({
            "type": "input_image",
            "image_url": format!("data:{};base64,{}", self.mime_type, self.data_base64),
            "detail": "auto"
        })
    }
}

/// `0:12`-style duration for audio chips and transcripts.
pub fn format_clock(ms: u64) -> String {
    let secs = ms / 1000;
    format!("{}:{:02}", secs / 60, secs % 60)
}

/// Compact whole-unit duration: `8s`, `1m 04s`, `30m`, `1h`, `1h 30m`.
pub fn format_duration_secs(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => {
            let (m, rem) = (secs / 60, secs % 60);
            if rem == 0 { format!("{m}m") } else { format!("{m}m {rem:02}s") }
        }
        _ => {
            let (h, rem) = (secs / 3600, secs % 3600 / 60);
            if rem == 0 { format!("{h}h") } else { format!("{h}h {rem:02}m") }
        }
    }
}

/// The first non-blank line of `text`, trimmed and cut to `max` characters.
pub fn one_line(text: &str, max: usize) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    if line.chars().count() <= max {
        line.to_owned()
    } else {
        format!(
            "{}…",
            line.chars().take(max.saturating_sub(1)).collect::<String>()
        )
    }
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
        format_clock(self.duration_ms)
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
    /// Input newly written to the prompt cache, which costs more than plain input.
    #[serde(default)]
    pub cache_write_tokens: u64,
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

    pub fn uncached_input_tokens(&self) -> u64 {
        self.input_tokens.saturating_sub(self.cached_input_tokens)
    }

    /// Accumulate token counters from another usage snapshot (timing fields stay per-request).
    pub fn add_usage(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.cached_input_tokens = self
            .cached_input_tokens
            .saturating_add(other.cached_input_tokens);
        self.cache_write_tokens = self.cache_write_tokens.saturating_add(other.cache_write_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.reasoning_output_tokens = self
            .reasoning_output_tokens
            .saturating_add(other.reasoning_output_tokens);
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
            HistoryItem::User {
                text,
                images,
                audio,
                ..
            } => {
                let mut content = Vec::new();
                if !text.is_empty() {
                    content.push(serde_json::json!({ "type": "input_text", "text": text }));
                }
                content.extend(images.iter().map(ImageAttachment::to_content_part));
                content.extend(audio.iter().map(AudioAttachment::to_content_part));
                serde_json::json!({ "type": "message", "role": "user", "content": content })
            }
            HistoryItem::Reasoning {
                id,
                summary,
                encrypted_content,
            } => {
                let summary_vals: Vec<Value> = summary
                    .iter()
                    .map(|s| serde_json::json!({ "type": "summary_text", "text": s }))
                    .collect();
                let mut obj = serde_json::json!({
                    "type": "reasoning",
                    "id": id,
                    "summary": summary_vals,
                });
                if let Some(enc) = encrypted_content {
                    obj["encrypted_content"] = enc.clone().into();
                }
                obj
            }
            HistoryItem::AssistantMessage { id, phase, text } => {
                let mut obj = serde_json::json!({
                    "type": "message",
                    "role": "assistant",
                    "status": "completed",
                    "content": [{ "type": "output_text", "text": text, "annotations": [] }],
                });
                if let Some(id) = id {
                    obj["id"] = id.clone().into();
                }
                if let Some(phase) = phase {
                    obj["phase"] = phase.clone().into();
                }
                obj
            }
            HistoryItem::ToolCall {
                id,
                call_id,
                name,
                is_custom,
                arguments,
            } => {
                let (ty, arg_key) = if *is_custom {
                    ("custom_tool_call", "input")
                } else {
                    ("function_call", "arguments")
                };
                serde_json::json!({
                    "type": ty,
                    "id": normalize_tool_item_id(id, *is_custom),
                    "call_id": clamp_id(call_id),
                    "name": name,
                    arg_key: arguments,
                    "status": "completed",
                })
            }
            HistoryItem::ToolOutput {
                call_id,
                is_custom,
                output,
                images,
            } => {
                let out_val = if images.is_empty() {
                    // Empty custom/function tool outputs (`""`) consistently drop the
                    // previous turn's KV cache entry on the Responses API.
                    if output.is_empty() {
                        Value::String("(empty output)".to_owned())
                    } else {
                        Value::String(output.clone())
                    }
                } else {
                    let mut parts = vec![serde_json::json!({ "type": "input_text", "text": output })];
                    parts.extend(images.iter().map(ImageAttachment::to_content_part));
                    Value::Array(parts)
                };
                let ty = if *is_custom {
                    "custom_tool_call_output"
                } else {
                    "function_call_output"
                };
                serde_json::json!({
                    "type": ty,
                    "call_id": clamp_id(call_id),
                    "output": out_val,
                })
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
    /// How many tokens the open thought has taken so far, from an agent that says.
    ReasoningTokens {
        item_id: String,
        tokens: u64,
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
    /// A subagent was explicitly closed (by the parent model or user) and can no longer be messaged.
    SubagentClosed {
        activity_id: String,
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
        #[serde(default)]
        model: Option<String>,
        #[serde(default)]
        fast: Option<bool>,
        cache_drop_warning: Option<String>,
    },
    /// How full the context is, from an agent that reports it apart from its requests' tokens.
    ContextUpdated {
        used_tokens: u64,
        context_window: u64,
    },
    /// Token usage from a compaction request (foreground or background). Counted in cumulative
    /// thread totals and cost without altering the live context meter or response speed.
    CompactionUsage {
        usage: TokenUsage,
        model: String,
        fast: bool,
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
        /// Estimated tokens in the freshly compacted context (refined on the next API response).
        #[serde(default)]
        tokens_after: u64,
    },
    /// The model a request went out on: sent for the first request and after every switch.
    ModelApplied {
        model: String,
        context_window: u64,
    },
    /// `/yolo on|off` mid-session. `agents_own`: it lifts the agent's own permission checks, not
    /// Chicken's credential fence.
    FenceChanged {
        agents_own: bool,
        yolo: bool,
    },
    /// The next request would pass the context ceiling, so the turn stopped before sending.
    ContextFull {
        estimated_tokens: u64,
        ceiling: u64,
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
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum RawOpt {
        Plain(String),
        Obj {
            #[serde(default, alias = "title")]
            label: Option<String>,
            #[serde(default)]
            description: Option<String>,
        },
        Other(serde::de::IgnoredAny),
    }
    #[derive(Deserialize)]
    struct RawQ {
        #[serde(default)]
        question: Option<String>,
        #[serde(default)]
        header: Option<String>,
        #[serde(default, alias = "is_multi_select")]
        multi_select: bool,
        #[serde(default)]
        options: Option<Vec<RawOpt>>,
    }
    let arr = if let Some(a) = val.as_array() {
        a.as_slice()
    } else if let Some(a) = val.get("questions").and_then(|v| v.as_array()) {
        a.as_slice()
    } else if val.is_object() && val.get("question").is_some() {
        std::slice::from_ref(val)
    } else {
        anyhow::bail!("ask needs a non-empty `questions` array");
    };
    if arr.is_empty() {
        anyhow::bail!("ask needs at least one question");
    }
    let trim_opt = |s: Option<String>| {
        s.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
    };
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let raw: RawQ = serde_json::from_value(item.clone())
            .map_err(|_| anyhow::anyhow!("question #{} has an invalid format", idx + 1))?;
        let question = trim_opt(raw.question)
            .ok_or_else(|| anyhow::anyhow!("question #{} is missing a `question` string", idx + 1))?;
        let raw_opts = raw
            .options
            .ok_or_else(|| anyhow::anyhow!("question #{} is missing an `options` array", idx + 1))?;
        let options: Vec<QuestionOption> = raw_opts
            .into_iter()
            .filter_map(|opt| match opt {
                RawOpt::Plain(s) => trim_opt(Some(s)).map(|label| QuestionOption {
                    label,
                    description: None,
                }),
                RawOpt::Obj { label, description } => {
                    trim_opt(label).map(|label| QuestionOption {
                        label,
                        description: trim_opt(description),
                    })
                }
                RawOpt::Other(_) => None,
            })
            .collect();
        if options.is_empty() {
            anyhow::bail!("question #{} needs at least one option", idx + 1);
        }
        out.push(QuestionSpec {
            question,
            header: trim_opt(raw.header),
            multi_select: raw.multi_select,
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
    Jobs,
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

    #[test]
    fn empty_tool_output_never_serializes_blank_string() {
        let item = HistoryItem::ToolOutput {
            call_id: "call_1".into(),
            is_custom: true,
            output: String::new(),
            images: vec![],
        };
        assert_eq!(
            item.to_wire_value(),
            serde_json::json!({
                "type": "custom_tool_call_output",
                "call_id": "call_1",
                "output": "(empty output)",
            })
        );
    }
}
