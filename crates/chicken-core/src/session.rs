use crate::types::{AudioAttachment, HistoryItem, TokenUsage, UserSource};
use anyhow::{Context, Result, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use chrono::Utc;
use rusqlite::{Connection, params};
use serde_json::json;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use uuid::Uuid;

pub struct SessionStore {
    pub session_id: String,
    /// Root session ID of THIS engine's own compaction chain (`P1` for `P1 -> P2`, `C1` for `C1 -> C2`).
    pub chain_id: String,
    /// Root session ID of the top-level thread tree, shared by `runs.sqlite` across parent & subagents.
    pub runs_chain_id: String,
    pub session_dir: PathBuf,
    pub runs_db_path: PathBuf,
    pub events_path: PathBuf,
    pub transcript_path: PathBuf,
    /// The conversation without tool traffic: user messages, model prose, and one line per
    /// stretch of tool calls. Cheap to read after a handoff.
    pub conversation_path: PathBuf,
    pub logs_dir: PathBuf,
    pub attachments_dir: PathBuf,
    telemetry: std::sync::Mutex<Connection>,
    /// Tool names called since the last message, for the next stretch line in conversation.md.
    pending_steps: std::sync::Mutex<Vec<String>>,
}

impl SessionStore {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open(
        home: &Path,
        resume: Option<&str>,
        cwd: &Path,
        model: &str,
        parent: Option<&ParentLink>,
        chain_id: Option<&str>,
        runs_chain_id: Option<&str>,
        prev_session: Option<&str>,
        carried: Option<usize>,
    ) -> Result<Self> {
        Self::open_with_provider(
            home,
            resume,
            cwd,
            model,
            crate::models::ProviderKind::Codex,
            parent,
            chain_id,
            runs_chain_id,
            prev_session,
            carried,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn open_with_provider(
        home: &Path,
        resume: Option<&str>,
        cwd: &Path,
        model: &str,
        provider: crate::models::ProviderKind,
        parent: Option<&ParentLink>,
        chain_id: Option<&str>,
        runs_chain_id: Option<&str>,
        prev_session: Option<&str>,
        carried: Option<usize>,
    ) -> Result<Self> {
        let session_id = match resume {
            Some(id) => Uuid::parse_str(id).context("invalid session id")?,
            None => Uuid::now_v7(),
        }
        .to_string();
        let session_dir = home.join("sessions").join(&session_id);
        let events_path = session_dir.join("events.jsonl");
        ensure!(
            resume.is_none() || events_path.is_file(),
            "session {session_id} not found"
        );
        let (resolved_chain_id, resolved_runs_chain_id) = if resume.is_some() {
            let (meta, _) = read_header(&events_path)?;
            ensure!(
                meta.session_id == session_id,
                "thread ID doesn't match its history"
            );
            ensure!(
                meta.cwd == cwd,
                "this thread belongs to {}; run chicken resume there",
                meta.cwd.display()
            );
            let own = meta.chain_id.unwrap_or_else(|| session_id.clone());
            let runs = meta
                .runs_chain_id
                .or_else(|| runs_chain_id.map(str::to_owned))
                .unwrap_or_else(|| own.clone());
            (own, runs)
        } else {
            let own = chain_id
                .map(str::to_owned)
                .unwrap_or_else(|| session_id.clone());
            let runs = runs_chain_id
                .map(str::to_owned)
                .unwrap_or_else(|| own.clone());
            (own, runs)
        };
        let runs_db_path = home
            .join("sessions")
            .join(&resolved_runs_chain_id)
            .join("runs.sqlite");
        let logs_dir = session_dir.join("logs");
        let attachments_dir = session_dir.join("attachments");
        fs::create_dir_all(&logs_dir)?;
        fs::create_dir_all(&attachments_dir)?;

        let transcript_path = session_dir.join("transcript.md");
        let conversation_path = session_dir.join("conversation.md");
        let telemetry = init_telemetry_db(&home.join("telemetry.sqlite"))?;
        if resume.is_none() {
            let header = format!(
                "# chicken session `{session_id}`\n- started: {}\n- cwd: `{}`\n- model: `{model}`\n\n---\n\n",
                Utc::now().to_rfc3339(),
                cwd.display()
            );
            fs::write(&transcript_path, header)?;
            fs::write(
                &conversation_path,
                format!("# chicken conversation `{session_id}`\nMessages only; tool calls are one line per stretch. Every call and output: {}\n\n", transcript_path.display()),
            )?;
            let mut f = append_file(&events_path)?;
            write_json_line(
                &mut f,
                &json!({
                    "type": "session_meta",
                    "session_id": session_id,
                    "chain_id": resolved_chain_id,
                    "runs_chain_id": resolved_runs_chain_id,
                    "prev_session": prev_session,
                    "carried": carried,
                    "cwd": cwd.display().to_string(),
                    "model": model,
                    "provider": provider,
                    "subagent": parent.is_some(),
                    "parent_session": parent.map(|p| &p.session_id),
                    "parent_chain": parent.map(|p| &p.parent_chain),
                    "agent_name": parent.map(|p| &p.name),
                    "title": parent.map(|p| &p.title),
                    "timestamp": Utc::now().to_rfc3339()
                })
            )?;
        }

        Ok(Self {
            session_id,
            chain_id: resolved_chain_id,
            runs_chain_id: resolved_runs_chain_id,
            session_dir,
            runs_db_path,
            events_path,
            transcript_path,
            conversation_path,
            logs_dir,
            attachments_dir,
            telemetry: std::sync::Mutex::new(telemetry),
            pending_steps: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// Appends something the user said (a message or steer) to `user_words.jsonl`.
    pub fn record_user_words(&self, w: &crate::handoff::UserWords) -> Result<()> {
        let mut f = append_file(self.session_dir.join("user_words.jsonl"))?;
        write_json_line(&mut f, w)
    }

    /// Everything the user said in this context, oldest first.
    pub fn user_words(&self) -> Vec<crate::handoff::UserWords> {
        read_words(&self.session_dir.join("user_words.jsonl"))
    }

    /// The first request of the whole handoff chain, if this context came from a handoff.
    pub fn origin(&self) -> Option<crate::handoff::UserWords> {
        read_words(&self.session_dir.join("origin.json")).into_iter().next()
    }

    pub fn set_origin(&self, w: &crate::handoff::UserWords) -> Result<()> {
        fs::write(
            self.session_dir.join("origin.json"),
            serde_json::to_string(w)?,
        )?;
        Ok(())
    }

    /// Records where the previous context's conversation lives, so the chain can be walked back.
    pub fn note_previous_conversation(&self, prev: &Path) -> Result<()> {
        let mut f = OpenOptions::new().append(true).open(&self.conversation_path)?;
        writeln!(f, "Continues from {}\n", prev.display())?;
        Ok(())
    }

    fn mirror_conversation(&self, item: &HistoryItem) -> Result<()> {
        let line = match item {
            HistoryItem::ToolCall { name, .. } => {
                self.pending_steps.lock().unwrap().push(name.clone());
                return Ok(());
            }
            HistoryItem::User { text, images, audio, .. } => {
                let mut extra = String::new();
                if !images.is_empty() {
                    extra.push_str(&format!(" [{} image(s)]", images.len()));
                }
                if !audio.is_empty() {
                    extra.push_str(&format!(" [{} voice note(s)]", audio.len()));
                }
                format!("## User ({}){extra}\n\n{text}\n", Utc::now().format("%H:%M"))
            }
            HistoryItem::AssistantMessage { text, .. } => {
                format!("## Assistant ({})\n\n{text}\n", Utc::now().format("%H:%M"))
            }
            _ => return Ok(()),
        };
        let steps = std::mem::take(&mut *self.pending_steps.lock().unwrap());
        let mut f = append_file(&self.conversation_path)?;
        if !steps.is_empty() {
            writeln!(f, "_[{}]_\n", stretch_line(&steps))?;
        }
        writeln!(f, "{line}")?;
        Ok(())
    }

    pub(crate) fn claim_writer(&self) -> Result<fs::File> {
        let file = OpenOptions::new().append(true).open(&self.events_path)?;
        // A process forked by another thread holds a copy of the lock until it execs, so a lock
        // released a moment ago can still look taken. Retry briefly before calling it a conflict.
        for _ in 0..20 {
            if file.try_lock().is_ok() {
                return Ok(file);
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        file.try_lock()
            .context("cannot lock this thread; is it already open in another chicken?")?;
        Ok(file)
    }

    pub fn append_history(&self, item: &HistoryItem) -> Result<()> {
        // Audio is stored as a WAV file under `attachments/`, never as base64 in events.jsonl.
        let offloaded;
        let item = match item {
            HistoryItem::User { source, text, images, audio, questions } if !audio.is_empty() => {
                offloaded = HistoryItem::User {
                    source: *source,
                    text: text.clone(),
                    images: images.clone(),
                    audio: audio.iter().map(|a| self.offload_audio(a)).collect::<Result<_>>()?,
                    questions: questions.clone(),
                };
                &offloaded
            }
            other => other,
        };
        let mut f = append_file(&self.events_path)?;
        #[derive(serde::Serialize)]
        struct HistoryLine<'a> {
            r#type: &'static str,
            timestamp: String,
            item: &'a HistoryItem,
        }
        write_json_line(&mut f, &HistoryLine {
            r#type: "history",
            timestamp: Utc::now().to_rfc3339(),
            item,
        })?;

        let _ = self.mirror_conversation(item);
        // Mirror human-readable transcript.md for free-range `/handoff` and `rg` lookup.
        let mut tf = append_file(&self.transcript_path)?;
        match item {
            HistoryItem::User { text, images, audio, .. } => {
                writeln!(tf, "## User ({})\n", Utc::now().format("%H:%M:%S"))?;
                for img in images {
                    writeln!(tf, "_[attached image: `{}`]_", img.path)?;
                }
                for a in audio {
                    let path = a.path.as_deref().unwrap_or(Path::new("unsaved"));
                    writeln!(tf, "_[audio {} · `{}`]_", a.duration_label(), path.display())?;
                }
                writeln!(tf, "{text}\n")?;
            }
            HistoryItem::AssistantMessage { phase, text, .. } => {
                let tag = phase.as_deref().unwrap_or("final");
                writeln!(
                    tf,
                    "## Assistant ({tag}, {})\n\n{text}\n",
                    Utc::now().format("%H:%M:%S")
                )?;
            }
            HistoryItem::ToolCall {
                name, arguments, ..
            } => {
                let preview = clip_for_transcript(arguments);
                writeln!(tf, "### Tool `{name}`\n```\n{preview}\n```\n")?;
            }
            HistoryItem::ToolOutput { output, .. } => {
                let preview = clip_for_transcript(output);
                writeln!(tf, "#### Output\n```\n{preview}\n```\n")?;
            }
            HistoryItem::Compaction { id, .. } => {
                writeln!(tf, "_[compaction `{id}`: the server's summary of the previous context]_\n")?;
            }
            _ => {}
        }
        Ok(())
    }

    pub fn load_history(&self) -> Result<Vec<HistoryItem>> {
        let mut out = Vec::new();
        // Older sessions recorded human words separately. Positive matches take precedence
        // over recognizing a notice by its text (the user may have pasted a whole job log).
        // Absence proves nothing: steers can be bundled and rollover tails copied verbatim.
        let human_words = std::cell::LazyCell::new(|| {
            self.user_words()
                .into_iter()
                .map(|w| w.text)
                .collect::<std::collections::HashSet<_>>()
        });
        let raw = fs::read(&self.events_path)?;
        let lines = split_byte_lines(&raw);
        let last_idx = lines.len().saturating_sub(1);
        let mut truncated_at: Option<usize> = None;
        for (index, (line_start, slice)) in lines.iter().enumerate() {
            if slice.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            let location = || {
                format!(
                    "invalid history at {}:{}",
                    self.events_path.display(),
                    index + 1
                )
            };
            let mut val: serde_json::Value = match serde_json::from_slice(slice) {
                Ok(v) => v,
                // Power loss / SIGKILL can leave a partial final line (even mid-UTF-8 char);
                // recover everything before it and truncate the corrupted tail on disk so
                // subsequent appends never glue onto it.
                Err(e) if index == last_idx && index > 0 => {
                    tracing::warn!("ignoring truncated trailing history line ({}): {e}", location());
                    truncated_at = Some(*line_start);
                    break;
                }
                Err(e) => return Err(e).with_context(location),
            };
            if val["type"] == "history" {
                let mut item = serde_json::from_value(val["item"].take()).with_context(location)?;
                if let HistoryItem::User { source, text, audio, .. } = &mut item {
                    if *source == UserSource::Legacy
                        && text.starts_with('[')
                        && human_words.contains(text)
                    {
                        *source = UserSource::Human;
                    }
                    audio.iter_mut().for_each(|a| self.rehydrate_audio(a));
                }
                out.push(item);
            }
        }
        if let Some(pos) = truncated_at {
            if let Ok(mut f) = OpenOptions::new().write(true).open(&self.events_path) {
                let _ = f.set_len(pos as u64);
                let _ = f.flush();
            }
        } else if !raw.is_empty() && !raw.ends_with(b"\n") {
            if let Ok(mut f) = append_file(&self.events_path) {
                let _ = f.write_all(b"\n");
            }
        }
        let repaired_outputs = repair_unpaired_tool_calls(&mut out);
        for item in &repaired_outputs {
            let _ = self.append_history(item);
        }
        Ok(out)
    }

    /// The persisted form of a clip: bytes on disk under `attachments/`, base64 dropped.
    /// A clip whose `path` already points at a readable file (the recorder saves there) is not
    /// rewritten; otherwise the bytes are written to `attachments/audio-<uuid>.<format>`.
    fn offload_audio(&self, a: &AudioAttachment) -> Result<AudioAttachment> {
        let path = match &a.path {
            Some(p) if p.is_file() => p.clone(),
            _ if a.data_base64.is_empty() => return Ok(a.clone()),
            _ => {
                let bytes = BASE64
                    .decode(&a.data_base64)
                    .context("invalid audio base64")?;
                let p = self
                    .attachments_dir
                    .join(format!("audio-{}.{}", Uuid::now_v7(), a.format));
                fs::write(&p, bytes)?;
                p
            }
        };
        Ok(AudioAttachment {
            data_base64: String::new(),
            path: Some(path),
            format: a.format.clone(),
            duration_ms: a.duration_ms,
        })
    }

    /// Restore a clip's bytes from its file so replay sends identical audio. A missing file
    /// leaves `data_base64` empty, which serializes as a short text placeholder.
    fn rehydrate_audio(&self, a: &mut AudioAttachment) {
        if !a.data_base64.is_empty() {
            return;
        }
        let Some(path) = &a.path else { return };
        let path = self.session_dir.join(path);
        match fs::read(&path) {
            Ok(bytes) => a.data_base64 = BASE64.encode(bytes),
            Err(e) => tracing::warn!("audio attachment {} unreadable: {e}", path.display()),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_turn_telemetry(
        &self,
        model: &str,
        effort: &str,
        fast: bool,
        usage: &TokenUsage,
        tool_calls: u64,
        tool_errors: u64,
        duplicate_reads: u64,
        wall_ms: u64,
        aborted: bool,
    ) -> Result<()> {
        let conn = self.telemetry.lock().unwrap();
        let mut insert = conn.prepare_cached(
            "INSERT INTO turn_telemetry (
                session_id, ts, model, effort, fast,
                input_tokens, cached_input_tokens, output_tokens, reasoning_tokens,
                tool_calls, tool_errors, duplicate_reads, wall_ms, aborted, cache_write_tokens
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
        )?;
        insert.execute(params![
            self.session_id,
            Utc::now().to_rfc3339(),
            model,
            effort,
            if fast { 1i64 } else { 0i64 },
            usage.input_tokens as i64,
            usage.cached_input_tokens as i64,
            usage.output_tokens as i64,
            usage.reasoning_output_tokens as i64,
            tool_calls as i64,
            tool_errors as i64,
            duplicate_reads as i64,
            wall_ms as i64,
            if aborted { 1i64 } else { 0i64 },
            usage.cache_write_tokens as i64
        ])?;
        Ok(())
    }

    pub fn save_log(&self, prefix: &str, content: &str) -> PathBuf {
        let name = format!("{prefix}-{}.log", Uuid::now_v7());
        let p = self.logs_dir.join(name);
        let _ = fs::write(&p, content);
        p
    }
}

/// Recorded in a subagent's thread header so its parent can list and restore it after a restart.
#[derive(Debug, Clone)]
pub struct ParentLink {
    pub session_id: String,
    /// Root session ID of the parent's compaction chain, so children survive parent compaction.
    pub parent_chain: String,
    /// Wire name under the parent, e.g. `agent-1`.
    pub name: String,
    /// The task the subagent was given, as its thread title.
    pub title: String,
}

#[derive(serde::Deserialize)]
struct Header {
    session_id: String,
    #[serde(default)]
    chain_id: Option<String>,
    #[serde(default)]
    runs_chain_id: Option<String>,
    #[serde(default)]
    prev_session: Option<String>,
    #[serde(default)]
    carried: Option<usize>,
    cwd: PathBuf,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    provider: Option<crate::models::ProviderKind>,
    #[serde(default)]
    subagent: bool,
    #[serde(default)]
    parent_session: Option<String>,
    #[serde(default)]
    parent_chain: Option<String>,
    #[serde(default)]
    agent_name: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

/// Mark a subagent session as explicitly closed so it is not resurrected on `/resume`.
pub fn mark_session_closed(home: &Path, session_id: &str) {
    let dir = home.join("sessions").join(session_id);
    if dir.is_dir() {
        let _ = fs::write(dir.join("closed"), b"");
    }
}

pub fn is_session_closed(home: &Path, session_id: &str) -> bool {
    home.join("sessions").join(session_id).join("closed").exists()
}

/// Metadata for a subagent thread eligible to be re-attached on `/resume`.
#[derive(Debug, Clone)]
pub struct ChildThread {
    pub id: String,
    pub name: Option<String>,
    pub title: String,
    pub modified: SystemTime,
}

/// Pair any `ToolCall` that never got a `ToolOutput` (e.g. crash / `SIGKILL` mid-tool) so the
/// Responses API accepts replay on `/resume`. Returns any synthetic outputs added.
fn repair_unpaired_tool_calls(history: &mut Vec<HistoryItem>) -> Vec<HistoryItem> {
    let answered: std::collections::HashSet<String> = history
        .iter()
        .filter_map(|item| match item {
            HistoryItem::ToolOutput { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    let mut repaired = Vec::with_capacity(history.len());
    let mut synthesized = Vec::new();
    let mut pending: Vec<(String, bool)> = Vec::new();
    let flush = |pending: &mut Vec<(String, bool)>,
                 dst: &mut Vec<HistoryItem>,
                 synth: &mut Vec<HistoryItem>| {
        for (call_id, is_custom) in pending.drain(..) {
            let item = HistoryItem::ToolOutput {
                call_id,
                is_custom,
                output: "[interrupted: harness stopped before this tool finished]".into(),
                images: Vec::new(),
            };
            synth.push(item.clone());
            dst.push(item);
        }
    };
    for item in history.drain(..) {
        match &item {
            HistoryItem::ToolCall { call_id, is_custom, .. } => {
                if !answered.contains(call_id) {
                    pending.push((call_id.clone(), *is_custom));
                }
                repaired.push(item);
            }
            HistoryItem::ToolOutput { .. } => {
                repaired.push(item);
            }
            _ => {
                flush(&mut pending, &mut repaired, &mut synthesized);
                repaired.push(item);
            }
        }
    }
    flush(&mut pending, &mut repaired, &mut synthesized);
    *history = repaired;
    synthesized
}

/// Split raw bytes on `\n` (trimming trailing `\r`), returning `(byte_offset, line_bytes)`.
fn split_byte_lines(raw: &[u8]) -> Vec<(usize, &[u8])> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < raw.len() {
        let start = pos;
        let end = match raw[pos..].iter().position(|&b| b == b'\n') {
            Some(rel) => {
                pos += rel + 1;
                start + rel
            }
            None => {
                pos = raw.len();
                raw.len()
            }
        };
        let mut slice = &raw[start..end];
        if slice.ends_with(b"\r") {
            slice = &slice[..slice.len() - 1];
        }
        out.push((start, slice));
    }
    out
}

/// Load the full display history across a compaction chain (oldest segment first) for UI
/// scrollback on `/resume`. Model replay still uses only the current session's `load_history()`.
pub fn load_chain_history(home: &Path, session_id: &str) -> Result<Vec<HistoryItem>> {
    const MAX_SEGMENTS: usize = 64;
    let mut segments: Vec<(bool, Option<usize>, Vec<HistoryItem>)> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut cur = Some(session_id.to_owned());

    while let Some(id) = cur.take() {
        if segments.len() >= MAX_SEGMENTS || !seen.insert(id.clone()) {
            break;
        }
        let dir = home.join("sessions").join(&id);
        let events_path = dir.join("events.jsonl");
        let Ok((meta, _)) = read_header(&events_path) else {
            break;
        };
        let Ok(items) = load_history_from_dir(&dir) else {
            break;
        };
        // Find predecessor: explicit `prev_session` header, else (for non-subagents only, so a
        // forked subagent never follows its parent's inherited COMPACTION_HEADER) extract from
        // the COMPACTION_HEADER transcript link.
        let prev = meta.prev_session.or_else(|| {
            if meta.subagent {
                return None;
            }
            items.iter().find_map(|item| match item {
                HistoryItem::User { text, .. } => {
                    let path = crate::handoff::previous_transcript(text)?;
                    let parent_dir = Path::new(path).parent()?;
                    let prev_id = parent_dir.file_name()?.to_str()?;
                    Uuid::parse_str(prev_id).ok().map(|u| u.to_string())
                }
                _ => None,
            })
        });
        segments.push((meta.subagent, meta.carried, items));
        cur = prev;
    }

    if segments.is_empty() {
        return Ok(Vec::new());
    }
    segments.reverse();

    let mut combined: Vec<HistoryItem> = Vec::new();
    let mut seen_calls: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut seen_outputs: std::collections::HashSet<String> = std::collections::HashSet::new();

    for (idx, (is_subagent, carried, mut seg)) in segments.into_iter().enumerate() {
        if idx == 0 {
            // For forked subagents (including nested grandchildren), strip inherited ancestor
            // history before THIS agent's own `<agent>\n...` marker so the pane starts with its
            // own task, matching live view behavior.
            if is_subagent
                && let Some(pos) = seg.iter().rposition(|i| {
                    matches!(i, HistoryItem::User { source: UserSource::Context, text, .. } if text.starts_with("<agent>\n"))
                })
            {
                seg.drain(..pos);
            }
            for item in &seg {
                match item {
                    HistoryItem::ToolCall { call_id, .. } => {
                        seen_calls.insert(call_id.clone());
                    }
                    HistoryItem::ToolOutput { call_id, .. } => {
                        seen_outputs.insert(call_id.clone());
                    }
                    _ => {}
                }
            }
            combined.extend(seg);
            continue;
        }
        // In follow-up compacted segments, skip repeated Developer prompt and re-injected
        // `<agent>` identity notice, and skip the exact `carried` rollover tail items recorded
        // in `session_meta` (never dropping real repeated user/assistant messages afterwards).
        let mut past_compaction_facts = false;
        let mut skip_carried: usize = 0;

        for item in seg {
            match &item {
                HistoryItem::Developer { .. } => continue,
                HistoryItem::Compaction { .. } => {
                    combined.push(item);
                    continue;
                }
                HistoryItem::User {
                    source: UserSource::Context,
                    text,
                    ..
                } if !past_compaction_facts
                    && crate::handoff::previous_transcript(text).is_some() =>
                {
                    past_compaction_facts = true;
                    skip_carried = carried.unwrap_or(0);
                    combined.push(item);
                    continue;
                }
                HistoryItem::User {
                    source: UserSource::Context,
                    text,
                    ..
                } if text.starts_with("<agent>\n") => continue,
                _ => {}
            }
            if skip_carried > 0 {
                skip_carried -= 1;
                match &item {
                    HistoryItem::ToolCall { call_id, .. } => {
                        seen_calls.insert(call_id.clone());
                    }
                    HistoryItem::ToolOutput { call_id, .. } => {
                        seen_outputs.insert(call_id.clone());
                    }
                    _ => {}
                }
                continue;
            }
            match &item {
                HistoryItem::ToolCall { call_id, .. } if !seen_calls.insert(call_id.clone()) => {
                    continue;
                }
                HistoryItem::ToolOutput { call_id, .. }
                    if !seen_outputs.insert(call_id.clone()) =>
                {
                    continue;
                }
                _ => {}
            }
            combined.push(item);
        }
    }
    Ok(combined)
}

fn has_intact_history(events_path: &Path, meta: &Header) -> bool {
    let Ok(raw) = fs::read(events_path) else {
        return false;
    };
    let has_prev = meta.prev_session.is_some();
    // A compacted rollover writes Developer + Compaction + facts + optional `<agent>` notice +
    // `carried` tail items. Requiring all of them prevents a mid-rollover crash from hiding the
    // intact predecessor or shifting `skip_carried` into new user messages.
    let needed = 3 + meta.carried.unwrap_or(0) + usize::from(meta.subagent);
    let mut history_count = 0usize;
    let mut saw_compaction = false;
    for (_, slice) in split_byte_lines(&raw).into_iter().skip(1) {
        if slice.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let Ok(val) = serde_json::from_slice::<serde_json::Value>(slice) else {
            continue;
        };
        if val["type"] == "history" {
            history_count += 1;
            if val["item"]["kind"] == "compaction" {
                saw_compaction = true;
            }
            if !has_prev {
                return true;
            }
            if saw_compaction && history_count >= needed {
                return true;
            }
        }
    }
    false
}

fn load_history_from_dir(session_dir: &Path) -> Result<Vec<HistoryItem>> {
    let events_path = session_dir.join("events.jsonl");
    let human_words = std::cell::LazyCell::new(|| {
        read_words(&session_dir.join("user_words.jsonl"))
            .into_iter()
            .map(|w| w.text)
            .collect::<std::collections::HashSet<_>>()
    });
    let mut out = Vec::new();
    let raw = fs::read(&events_path)?;
    let lines = split_byte_lines(&raw);
    let last_idx = lines.len().saturating_sub(1);
    for (index, (_, slice)) in lines.into_iter().enumerate() {
        if slice.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let location = || format!("invalid history at {}:{}", events_path.display(), index + 1);
        let mut val: serde_json::Value = match serde_json::from_slice(slice) {
            Ok(v) => v,
            Err(e) if index == last_idx && index > 0 => {
                tracing::warn!("ignoring truncated trailing history line ({}): {e}", location());
                break;
            }
            Err(e) => return Err(e).with_context(location),
        };
        if val["type"] == "history" {
            let mut item = serde_json::from_value(val["item"].take()).with_context(location)?;
            if let HistoryItem::User { source, text, .. } = &mut item
                && *source == UserSource::Legacy
                && text.starts_with('[')
                && human_words.contains(text)
            {
                *source = UserSource::Human;
            }
            out.push(item);
        }
    }
    let _ = repair_unpaired_tool_calls(&mut out);
    Ok(out)
}

/// Non-closed subagent threads belonging to `parent_session_id` / `parent_chain_id`, deduplicated
/// by `agent_name` (keeping each agent's newest intact compacted session), oldest first, plus
/// the highest `agent-N` number ever used under this parent (including closed ones) so new
/// subagents never collide with previously closed names.
pub fn live_child_threads(
    home: &Path,
    parent_session_id: &str,
    parent_chain_id: &str,
) -> Result<(Vec<ChildThread>, u64)> {
    let mut latest_by_key: std::collections::HashMap<String, (Header, SystemTime)> =
        std::collections::HashMap::new();
    let mut closed_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut max_agent_num = 0u64;
    for (meta, modified) in scan_session_headers(home) {
        if !meta.subagent || meta.session_id == parent_session_id {
            continue;
        }
        let belongs = meta.parent_session.as_deref() == Some(parent_session_id)
            || meta.parent_chain.as_deref() == Some(parent_chain_id);
        if !belongs {
            continue;
        }
        // Skip legacy subagent sessions written before durable subagent naming (`agent_name`).
        let Some(agent_name) = meta.agent_name.clone() else {
            continue;
        };
        if let Some(n) = agent_name
            .strip_prefix("agent-")
            .and_then(|s| s.parse::<u64>().ok())
        {
            max_agent_num = max_agent_num.max(n);
        }
        // Record closed markers across ALL segments (even before intact-history filtering) so
        // closing a subagent mid-compaction cannot be undone by an untombstoned rollover segment.
        if is_session_closed(home, &meta.session_id) {
            closed_keys.insert(agent_name.clone());
        }
        let events_path = home.join("sessions").join(&meta.session_id).join("events.jsonl");
        // Ignore incomplete sessions from a crash mid-compaction so we fall back to the intact predecessor.
        if !has_intact_history(&events_path, &meta) {
            continue;
        }
        match latest_by_key.get(&agent_name) {
            // UUIDv7 IDs are monotonic in creation time; prefer newer session_id (then mtime).
            Some((prev, prev_mod))
                if (meta.session_id.as_str(), modified) <= (prev.session_id.as_str(), *prev_mod) =>
            {
                continue;
            }
            _ => {
                latest_by_key.insert(agent_name, (meta, modified));
            }
        }
    }
    let mut out: Vec<ChildThread> = latest_by_key
        .into_iter()
        .filter(|(key, (meta, _))| {
            !closed_keys.contains(key) && !is_session_closed(home, &meta.session_id)
        })
        .map(|(_, (meta, modified))| ChildThread {
            id: meta.session_id,
            name: meta.agent_name,
            title: meta.title.unwrap_or_default(),
            modified,
        })
        .collect();
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok((out, max_agent_num))
}

fn scan_session_headers(home: &Path) -> Vec<(Header, SystemTime)> {
    let Ok(dir) = fs::read_dir(home.join("sessions")) else {
        return Vec::new();
    };
    dir.flatten()
        .filter_map(|entry| {
            let (meta, reader) = read_header(&entry.path().join("events.jsonl")).ok()?;
            let modified = reader.get_ref().metadata().ok()?.modified().ok()?;
            Some((meta, modified))
        })
        .collect()
}

/// Subagent threads started by `parent_id`, oldest first. Each can be opened with `--resume`
/// like any thread; the resume picker leaves them out.
pub fn child_threads(home: &Path, parent_id: &str) -> Result<Vec<ThreadSummary>> {
    let mut out: Vec<_> = scan_session_headers(home)
        .into_iter()
        .filter(|(meta, _)| meta.parent_session.as_deref() == Some(parent_id))
        .map(|(meta, modified)| ThreadSummary {
            id: meta.session_id,
            title: meta.title.unwrap_or_default(),
            cwd: meta.cwd,
            modified,
        })
        .collect();
    out.sort_by_key(|t| t.modified);
    Ok(out)
}

fn read_header(path: &Path) -> Result<(Header, BufReader<fs::File>)> {
    let mut reader = BufReader::new(fs::File::open(path)?);
    let mut line = String::new();
    reader.read_line(&mut line)?;
    Ok((
        serde_json::from_str(&line).context("invalid thread header")?,
        reader,
    ))
}

#[derive(Debug, Clone)]
pub struct ThreadSummary {
    pub id: String,
    pub title: String,
    pub cwd: PathBuf,
    pub modified: SystemTime,
}

/// Strip control characters, surrounding quotes, and trailing periods from a thread title.
pub fn clean_title(title: &str) -> String {
    title
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .trim_matches(['"', '\'', '`'])
        .trim_end_matches('.')
        .trim()
        .to_owned()
}

/// Save a concise generated title for a session so `/resume` and window titles reuse it.
pub fn save_thread_title(home: &Path, session_id: &str, title: &str) -> Result<()> {
    let clean = clean_title(title);
    if clean.is_empty() {
        return Ok(());
    }
    let dir = home.join("sessions").join(session_id);
    if dir.is_dir() {
        fs::write(dir.join("title.txt"), clean)?;
    }
    Ok(())
}

/// Load a saved generated title for a session, if one exists.
pub fn load_thread_title(home: &Path, session_id: &str) -> Option<String> {
    read_title(&home.join("sessions").join(session_id))
}

fn read_title(dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(dir.join("title.txt")).ok()?;
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// An image or voice note attached to a stashed prompt (`Ctrl+S`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StashedMedia {
    /// Display label inside `StashedPrompt::text`, e.g. `[Image #1]` or `[Audio #1 0:08]`.
    pub label: String,
    /// `"image"` or `"audio"`.
    pub kind: String,
    pub path: String,
    #[serde(default)]
    pub mime: String,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub bytes: u64,
}

/// A draft stashed on a thread via `Ctrl+S` and persisted across exit & `/resume`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct StashedPrompt {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub media: Vec<StashedMedia>,
}

/// Persist a thread's LIFO prompt stash to `<session_dir>/stash.json` (removing the file when empty).
pub fn save_thread_stash(home: &Path, session_id: &str, stash: &[StashedPrompt]) -> Result<()> {
    let dir = home.join("sessions").join(session_id);
    if !dir.is_dir() {
        return Ok(());
    }
    let path = dir.join("stash.json");
    if stash.is_empty() {
        let _ = fs::remove_file(path);
        return Ok(());
    }
    let body = serde_json::to_string_pretty(stash)?;
    fs::write(path, body)?;
    Ok(())
}

/// Load a thread's saved prompt stash, if any.
pub fn load_thread_stash(home: &Path, session_id: &str) -> Vec<StashedPrompt> {
    let path = home.join("sessions").join(session_id).join("stash.json");
    let Ok(raw) = fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

/// Cumulative token usage, request count, and per-request estimated API cost recorded in
/// `telemetry.sqlite` for `session_id` (across compaction chains and all child subagents,
/// including their compactions). Used to seed `/stats` on `/resume`.
pub fn load_session_usage(home: &Path, session_id: &str) -> crate::usage::SessionUsage {
    let db = home.join("telemetry.sqlite");
    if !db.is_file() {
        return crate::usage::SessionUsage::default();
    }
    let Ok(conn) = Connection::open(&db) else {
        return crate::usage::SessionUsage::default();
    };
    // Scan session headers once and traverse both compaction predecessors and child subagents.
    let mut children_by_parent: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    let mut prev_by_session: std::collections::HashMap<String, String> =
        std::collections::HashMap::new();
    for (meta, _) in scan_session_headers(home) {
        if let Some(prev) = meta.prev_session {
            prev_by_session.insert(meta.session_id.clone(), prev);
        }
        if let Some(parent) = meta.parent_session {
            children_by_parent
                .entry(parent)
                .or_default()
                .push(meta.session_id.clone());
        }
        if let Some(parent_chain) = meta.parent_chain {
            children_by_parent
                .entry(parent_chain)
                .or_default()
                .push(meta.session_id);
        }
    }
    let mut queue = std::collections::VecDeque::from([session_id.to_owned()]);
    let mut seen = std::collections::HashSet::from([session_id.to_owned()]);
    let mut ids = Vec::new();
    while let Some(id) = queue.pop_front() {
        if let Some(prev) = prev_by_session.get(&id)
            && seen.insert(prev.clone())
        {
            queue.push_back(prev.clone());
        }
        if let Some(children) = children_by_parent.get(&id) {
            for child in children {
                if seen.insert(child.clone()) {
                    queue.push_back(child.clone());
                }
            }
        }
        ids.push(id);
    }
    let column = |name: &str| if telemetry_has_column(&conn, name) { name.to_owned() } else { "0".into() };
    // One row per request: what a request costs can depend on its own size.
    let sql = format!(
        "SELECT model, {}, input_tokens, cached_input_tokens, output_tokens, reasoning_tokens, {}
         FROM turn_telemetry
         WHERE session_id = ?1
           AND (aborted = 0 OR input_tokens > 0 OR output_tokens > 0)",
        column("fast"),
        column("cache_write_tokens"),
    );
    let Ok(mut stmt) = conn.prepare(&sql) else {
        return crate::usage::SessionUsage::default();
    };
    let mut summary = crate::usage::SessionUsage::default();
    for id in ids {
        let Ok(rows) = stmt.query_map(params![id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
            ))
        }) else {
            continue;
        };
        for row in rows.flatten() {
            let (model, fast, inp, cached, out, reason, written) = row;
            let request = TokenUsage {
                input_tokens: inp.max(0) as u64,
                cached_input_tokens: cached.max(0) as u64,
                cache_write_tokens: written.max(0) as u64,
                output_tokens: out.max(0) as u64,
                reasoning_output_tokens: reason.max(0) as u64,
                ..Default::default()
            };
            summary.record(&request, &model, fast != 0);
        }
    }
    summary
}

fn summarize(path: &Path, filter_cwd: Option<&Path>) -> Result<Option<ThreadSummary>> {
    let (meta, reader) = read_header(&path.join("events.jsonl"))?;
    if meta.subagent
        || filter_cwd.is_some_and(|cwd| meta.cwd != cwd)
        || path.file_name() != Some(meta.session_id.as_ref())
        || Uuid::parse_str(&meta.session_id).is_err()
    {
        return Ok(None);
    }
    let modified = reader.get_ref().metadata()?.modified()?;
    let saved_title = read_title(path).or_else(|| {
        read_words(&path.join("origin.json"))
            .into_iter()
            .next()
            .map(|w| w.text.split_whitespace().collect::<Vec<_>>().join(" "))
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(320).collect())
    });
    // Stop at the opening non-context user message. Tool outputs can dwarf the rest of a thread.
    let mut saw_any_user = false;
    for line in reader.lines() {
        let Ok(line) = line else { break };
        let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) else {
            continue;
        };
        let item = &event["item"];
        if item["kind"] != "user" {
            continue;
        }
        saw_any_user = true;
        if item["source"].as_str() == Some("context") {
            continue;
        }
        let text = item["text"].as_str().unwrap_or_default();
        let fallback = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let title = saved_title.unwrap_or_else(|| {
            if fallback.is_empty() && item["audio"].as_array().is_some_and(|a| !a.is_empty()) {
                "Voice note".into()
            } else if fallback.is_empty() {
                "Attached image".into()
            } else {
                fallback.chars().take(320).collect()
            }
        });
        return Ok(Some(ThreadSummary {
            id: meta.session_id,
            title,
            cwd: meta.cwd,
            modified,
        }));
    }
    if saw_any_user
        && let Some(title) = saved_title
    {
        return Ok(Some(ThreadSummary {
            id: meta.session_id,
            title,
            cwd: meta.cwd,
            modified,
        }));
    }
    Ok(None)
}

/// Saved working directory for a thread ID, if its `events.jsonl` header is readable.
pub fn thread_cwd(home: &Path, id: &str) -> Option<PathBuf> {
    let (meta, _) = read_header(&home.join("sessions").join(id).join("events.jsonl")).ok()?;
    Some(meta.cwd)
}

/// Which provider owns a saved thread (defaults to Codex for legacy sessions without the field).
pub fn thread_provider(home: &Path, id: &str) -> crate::models::ProviderKind {
    read_header(&home.join("sessions").join(id).join("events.jsonl"))
        .ok()
        .and_then(|(meta, _)| meta.provider)
        .unwrap_or(crate::models::ProviderKind::Codex)
}

/// The model slug recorded when a thread started, if any.
pub fn thread_model(home: &Path, id: &str) -> Option<String> {
    read_header(&home.join("sessions").join(id).join("events.jsonl"))
        .ok()
        .and_then(|(meta, _)| meta.model)
}

/// Persist the live ACP backend session ID beside Chicken's session files so `/resume` can
/// reconnect the exact backend session without rewriting `events.jsonl`.
pub fn save_acp_session_id(session_dir: &Path, acp_session_id: &str) -> Result<()> {
    fs::create_dir_all(session_dir)?;
    let tmp = session_dir.join("acp_session.json.tmp");
    fs::write(
        &tmp,
        serde_json::to_string(&json!({ "acp_session_id": acp_session_id }))?,
    )?;
    fs::rename(&tmp, session_dir.join("acp_session.json"))?;
    Ok(())
}

/// Load a previously saved ACP backend session ID for `/resume`.
pub fn load_acp_session_id(session_dir: &Path) -> Option<String> {
    let raw = fs::read_to_string(session_dir.join("acp_session.json")).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    val["acp_session_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

fn recent_threads_filtered(home: &Path, filter_cwd: Option<&Path>) -> Result<Vec<ThreadSummary>> {
    let dir = home.join("sessions");
    if !dir.try_exists()? {
        return Ok(vec![]);
    }
    // Hide pre-compaction segments that have been superseded by an intact successor so `/resume`
    // always opens the latest segment of a compacted thread.
    let superseded: std::collections::HashSet<String> = scan_session_headers(home)
        .into_iter()
        .filter_map(|(meta, _)| {
            let prev = meta.prev_session.clone()?;
            let events_path = dir.join(&meta.session_id).join("events.jsonl");
            has_intact_history(&events_path, &meta).then_some(prev)
        })
        .collect();
    let mut threads: Vec<_> = fs::read_dir(dir)?
        .flatten()
        .filter_map(|e| summarize(&e.path(), filter_cwd).ok().flatten())
        .filter(|t| !superseded.contains(&t.id))
        .collect();
    threads.sort_by_key(|t| std::cmp::Reverse(t.modified));
    Ok(threads)
}

pub fn recent_threads(home: &Path, cwd: &Path) -> Result<Vec<ThreadSummary>> {
    recent_threads_filtered(home, Some(cwd))
}

/// Recent top-level threads across all directories, newest first.
pub fn all_threads(home: &Path) -> Result<Vec<ThreadSummary>> {
    recent_threads_filtered(home, None)
}

fn read_words(path: &Path) -> Vec<crate::handoff::UserWords> {
    let Ok(s) = fs::read_to_string(path) else {
        return Vec::new();
    };
    s.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// `23 steps: bash ×14, read ×6, edit ×3`, most-used first.
fn stretch_line(steps: &[String]) -> String {
    let mut counts: Vec<(String, usize)> = Vec::new();
    for s in steps {
        match counts.iter_mut().find(|(n, _)| n == s) {
            Some((_, c)) => *c += 1,
            None => counts.push((s.clone(), 1)),
        }
    }
    counts.sort_by_key(|b| std::cmp::Reverse(b.1));
    let parts: Vec<String> = counts
        .iter()
        .map(|(n, c)| if *c == 1 { n.clone() } else { format!("{n} ×{c}") })
        .collect();
    let noun = if steps.len() == 1 { "step" } else { "steps" };
    format!("{} {noun}: {}", steps.len(), parts.join(", "))
}

fn clip_for_transcript(s: &str) -> String {
    const MAX: usize = 2000;
    if s.len() <= MAX {
        return s.to_string();
    }
    let cut = s.floor_char_boundary(MAX);
    format!("{}… [{} bytes]", &s[..cut], s.len())
}

fn append_file(path: impl AsRef<Path>) -> std::io::Result<fs::File> {
    OpenOptions::new().create(true).append(true).open(path)
}

// `writeln!(file, "{}", value)` writes individual JSON fragments to the OS.
// Coalesce a single record, but don't defer persistence past this call.
fn write_json_line(file: &mut fs::File, record: &impl serde::Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(record)?;
    bytes.push(b'\n');
    file.write_all(&bytes)?;
    Ok(())
}

fn telemetry_has_column(conn: &Connection, name: &str) -> bool {
    conn.prepare("PRAGMA table_info(turn_telemetry)")
        .ok()
        .and_then(|mut stmt| {
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))
                .ok()?
                .flatten()
                .collect();
            Some(cols.iter().any(|c| c == name))
        })
        .unwrap_or(false)
}

fn init_telemetry_db(path: &Path) -> Result<Connection> {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p)?;
    }
    let conn = Connection::open(path)?;
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS turn_telemetry (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            ts TEXT NOT NULL,
            model TEXT NOT NULL,
            effort TEXT NOT NULL,
            fast INTEGER NOT NULL DEFAULT 0,
            input_tokens INTEGER NOT NULL,
            cached_input_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            reasoning_tokens INTEGER NOT NULL,
            tool_calls INTEGER NOT NULL,
            tool_errors INTEGER NOT NULL,
            duplicate_reads INTEGER NOT NULL,
            wall_ms INTEGER NOT NULL,
            aborted INTEGER NOT NULL,
            cache_write_tokens INTEGER NOT NULL DEFAULT 0
        );",
    )?;
    for column in ["fast", "cache_write_tokens"] {
        if !telemetry_has_column(&conn, column) {
            conn.execute(
                &format!("ALTER TABLE turn_telemetry ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0"),
                [],
            )?;
        }
    }
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_is_visible_to_other_readers_between_calls() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let store = SessionStore::open(home, None, home, "m", None, None, None, None, None).unwrap();
        let usage = TokenUsage { input_tokens: 5, ..Default::default() };
        for n in 1..=3 {
            store.record_turn_telemetry("m", "high", false, &usage, 1, 0, 0, 10, false).unwrap();
            let summary = load_session_usage(home, &store.session_id);
            assert_eq!((summary.usage.input_tokens, summary.calls), (5 * n, n));
        }
    }

    #[test]
    fn load_session_usage_prices_each_model_and_fast_tier_separately() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let parent = SessionStore::open(home, None, home, "gpt-6.3-astra", None, None, None, None, None).unwrap();
        let child = SessionStore::open(
            home,
            None,
            home,
            "gpt-5.4-mini",
            Some(&ParentLink {
                session_id: parent.session_id.clone(),
                parent_chain: parent.chain_id.clone(),
                name: "agent-1".into(),
                title: "sub".into(),
            }),
            None,
            Some(&parent.runs_chain_id),
            None,
            None,
        )
        .unwrap();
        // 1M fresh input on astra (long request): $16.00
        let astra_usage = TokenUsage { input_tokens: 1_000_000, ..Default::default() };
        parent
            .record_turn_telemetry("gpt-6.3-astra", "high", false, &astra_usage, 0, 0, 0, 10, false)
            .unwrap();
        // 1M fresh input on mini (fast 2x): $1.50
        let mini_usage = TokenUsage { input_tokens: 1_000_000, ..Default::default() };
        child
            .record_turn_telemetry("gpt-5.4-mini", "low", true, &mini_usage, 0, 0, 0, 10, false)
            .unwrap();
        // Cancelled 0-token attempt shouldn't inflate calls.
        parent
            .record_turn_telemetry("gpt-6.3-astra", "high", false, &TokenUsage::default(), 0, 0, 0, 5, true)
            .unwrap();

        let summary = load_session_usage(home, &parent.session_id);
        assert_eq!(summary.usage.input_tokens, 2_000_000);
        assert_eq!(summary.calls, 2);
        assert!((summary.cost_usd - 17.50).abs() < 1e-6, "got {}", summary.cost_usd);
    }

    #[test]
    fn legacy_pasted_notices_are_human_when_recorded_as_user_words() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::open(home.path(), None, home.path(), "m", None, None, None, None, None).unwrap();
        let text = "[Background job job_1 (test) exited 0 after 1.0s. Full log: /s/logs/job_1.log]";
        let item = HistoryItem::notice(UserSource::Legacy, text.into());
        store.append_history(&item).unwrap();
        store.record_user_words(&crate::handoff::UserWords {
            time: "11:29".into(),
            text: text.into(),
        }).unwrap();
        let loaded = store.load_history().unwrap();
        assert!(matches!(loaded[0], HistoryItem::User { source: UserSource::Human, .. }));
        assert_eq!(item.to_wire_value(), loaded[0].to_wire_value());
    }

    #[test]
    fn audio_persists_as_file_and_replays_bytes() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("proj");
        let store = SessionStore::open(home.path(), None, &cwd, "m", None, None, None, None, None).unwrap();
        let wav = b"RIFF....WAVEfmt fake".to_vec();
        let item = HistoryItem::User {
            source: UserSource::Human,
            text: "listen".into(),
            images: vec![],
            audio: vec![AudioAttachment {
                format: "wav".into(),
                data_base64: BASE64.encode(&wav),
                duration_ms: 12_000,
                path: None,
            }],
            questions: vec![],
        };
        store.append_history(&item).unwrap();

        let events = fs::read_to_string(&store.events_path).unwrap();
        assert!(
            !events.contains(&BASE64.encode(&wav)),
            "base64 leaked into events.jsonl"
        );
        let transcript = fs::read_to_string(&store.transcript_path).unwrap();
        assert!(transcript.contains("[audio 0:12 · `"), "{transcript}");

        let loaded = store.load_history().unwrap();
        let HistoryItem::User { audio, .. } = &loaded[0] else {
            panic!("expected user item")
        };
        let saved = audio[0].path.clone().unwrap();
        assert!(saved.starts_with(&store.attachments_dir));
        assert_eq!(fs::read(&saved).unwrap(), wav);
        assert_eq!(loaded[0].to_wire_value(), item.to_wire_value());

        // A clip the recorder already saved is referenced in place, not copied.
        let before = fs::read_dir(&store.attachments_dir).unwrap().count();
        store.append_history(&loaded[0]).unwrap();
        assert_eq!(
            fs::read_dir(&store.attachments_dir).unwrap().count(),
            before
        );

        // Lost file: loads anyway, becomes a text placeholder.
        fs::remove_file(&saved).unwrap();
        let reloaded = store.load_history().unwrap();
        let part = &reloaded[0].to_wire_value()["content"][1];
        assert_eq!(part["type"], "input_text");
    }

    #[test]
    fn stash_round_trips_and_cleans_up_when_empty() {
        let home = tempfile::tempdir().unwrap();
        let cwd = home.path().join("proj");
        let store = SessionStore::open(home.path(), None, &cwd, "m", None, None, None, None, None).unwrap();
        assert!(load_thread_stash(home.path(), &store.session_id).is_empty());

        let items = vec![
            StashedPrompt {
                text: "first draft".into(),
                media: vec![],
            },
            StashedPrompt {
                text: "check [Image #1]".into(),
                media: vec![StashedMedia {
                    label: "[Image #1]".into(),
                    kind: "image".into(),
                    path: "/tmp/shot.png".into(),
                    mime: "image/png".into(),
                    duration_ms: 0,
                    bytes: 0,
                }],
            },
        ];
        save_thread_stash(home.path(), &store.session_id, &items).unwrap();
        assert_eq!(load_thread_stash(home.path(), &store.session_id), items);

        save_thread_stash(home.path(), &store.session_id, &[]).unwrap();
        assert!(!store.session_dir.join("stash.json").exists());
        assert!(load_thread_stash(home.path(), &store.session_id).is_empty());
    }
}
