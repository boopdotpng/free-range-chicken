use crate::auth::chicken_home;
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
    pub session_dir: PathBuf,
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
    pub fn create_new(cwd: &Path, model: &str) -> Result<Self> {
        Self::open(&chicken_home(), None, cwd, model, None)
    }

    pub fn open_existing(session_id: &str, cwd: &Path, model: &str) -> Result<Self> {
        Self::open(&chicken_home(), Some(session_id), cwd, model, None)
    }

    pub(crate) fn open(
        home: &Path,
        resume: Option<&str>,
        cwd: &Path,
        model: &str,
        parent: Option<&ParentLink>,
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
        if resume.is_some() {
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
        }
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
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&events_path)?;
            write_json_line(
                &mut f,
                &json!({
                    "type": "session_meta",
                    "session_id": session_id,
                    "cwd": cwd.display().to_string(),
                    "model": model,
                    "subagent": parent.is_some(),
                    "parent_session": parent.map(|p| &p.session_id),
                    "title": parent.map(|p| &p.title),
                    "timestamp": Utc::now().to_rfc3339()
                })
            )?;
        }

        Ok(Self {
            session_id,
            session_dir,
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
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.session_dir.join("user_words.jsonl"))?;
        write_json_line(&mut f, &json!({"time": w.time, "text": w.text}))?;
        Ok(())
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
            json!({"time": w.time, "text": w.text}).to_string(),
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
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.conversation_path)?;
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
            HistoryItem::User {
                source,
                text,
                images,
                audio,
                questions,
            } if !audio.is_empty() => {
                offloaded = HistoryItem::User {
                    source: *source,
                    text: text.clone(),
                    images: images.clone(),
                    audio: audio
                        .iter()
                        .map(|a| self.offload_audio(a))
                        .collect::<Result<_>>()?,
                    questions: questions.clone(),
                };
                &offloaded
            }
            other => other,
        };
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.events_path)?;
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
        let mut tf = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.transcript_path)?;
        match item {
            HistoryItem::User {
                text,
                images,
                audio,
                ..
            } => {
                writeln!(tf, "## User ({})\n", Utc::now().format("%H:%M:%S"))?;
                for img in images {
                    writeln!(tf, "_[attached image: `{}`]_", img.path)?;
                }
                for a in audio {
                    let path = a.path.as_deref().unwrap_or(Path::new("unsaved"));
                    writeln!(
                        tf,
                        "_[audio {} · `{}`]_",
                        a.duration_label(),
                        path.display()
                    )?;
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
        let raw = fs::read_to_string(&self.events_path)?;
        for (index, line) in raw.lines().enumerate() {
            let location = || {
                format!(
                    "invalid history at {}:{}",
                    self.events_path.display(),
                    index + 1
                )
            };
            let mut val: serde_json::Value = serde_json::from_str(line).with_context(location)?;
            if val.get("type").and_then(|v| v.as_str()) == Some("history") {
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
            ..a.clone()
        })
    }

    /// Restore a clip's bytes from its file so replay sends identical audio. A missing file
    /// leaves `data_base64` empty, which serializes as a short text placeholder.
    fn rehydrate_audio(&self, a: &mut AudioAttachment) {
        if !a.data_base64.is_empty() {
            return;
        }
        let Some(path) = &a.path else { return };
        let path = if path.is_relative() {
            self.session_dir.join(path)
        } else {
            path.clone()
        };
        match fs::read(&path) {
            Ok(bytes) => a.data_base64 = BASE64.encode(bytes),
            Err(e) => tracing::warn!("audio attachment {} unreadable: {e}", path.display()),
        }
    }

    pub fn record_turn_telemetry(
        &self,
        model: &str,
        effort: &str,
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
                session_id, ts, model, effort,
                input_tokens, cached_input_tokens, output_tokens, reasoning_tokens,
                tool_calls, tool_errors, duplicate_reads, wall_ms, aborted
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        )?;
        insert.execute(params![
            self.session_id,
            Utc::now().to_rfc3339(),
            model,
            effort,
            usage.input_tokens as i64,
            usage.cached_input_tokens as i64,
            usage.output_tokens as i64,
            usage.reasoning_output_tokens as i64,
            tool_calls as i64,
            tool_errors as i64,
            duplicate_reads as i64,
            wall_ms as i64,
            if aborted { 1i64 } else { 0i64 }
        ])?;
        Ok(())
    }

    pub fn query_context_rot_stats(&self) -> Result<String> {
        let conn = self.telemetry.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT
                CASE
                    WHEN input_tokens < 50000 THEN '000-050k'
                    WHEN input_tokens < 100000 THEN '050-100k'
                    WHEN input_tokens < 150000 THEN '100-150k'
                    WHEN input_tokens < 200000 THEN '150-200k'
                    ELSE '200-272k'
                END AS bucket,
                COUNT(*),
                ROUND(100.0 * SUM(cached_input_tokens) / MAX(1, SUM(input_tokens)), 1),
                SUM(tool_calls),
                SUM(tool_errors),
                SUM(duplicate_reads),
                SUM(aborted)
             FROM turn_telemetry
             GROUP BY 1
             ORDER BY 1",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, f64>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?;

        let mut out = String::from("Context-Rot & Cache Telemetry (by input token bucket):\n");
        out.push_str("  Bucket    | Calls | Cache% | Tools | Errs | DupReads | Aborts\n");
        out.push_str("  ----------+-------+--------+-------+------+----------+-------\n");
        let mut any = false;
        for row in rows.flatten() {
            any = true;
            out.push_str(&format!(
                "  {:9} | {:5} | {:5.1}% | {:5} | {:4} | {:8} | {:6}\n",
                row.0, row.1, row.2, row.3, row.4, row.5, row.6
            ));
        }
        if !any {
            out.push_str("  (no turns recorded yet)\n");
        }
        Ok(out)
    }

    pub fn save_log(&self, prefix: &str, content: &str) -> PathBuf {
        let name = format!("{prefix}-{}.log", Uuid::now_v7());
        let p = self.logs_dir.join(name);
        let _ = fs::write(&p, content);
        p
    }
}

/// Recorded in a subagent's thread header so its parent can list it after a restart.
#[derive(Debug, Clone)]
pub struct ParentLink {
    pub session_id: String,
    /// The task the subagent was given, as its thread title.
    pub title: String,
}

#[derive(serde::Deserialize)]
struct Header {
    session_id: String,
    cwd: PathBuf,
    #[serde(default)]
    subagent: bool,
    #[serde(default)]
    parent_session: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

/// Subagent threads started by `parent_id`, oldest first. Each can be opened with `--resume`
/// like any thread; the resume picker leaves them out.
pub fn child_threads(home: &Path, parent_id: &str) -> Result<Vec<ThreadSummary>> {
    let mut out = Vec::new();
    let Ok(dir) = fs::read_dir(home.join("sessions")) else {
        return Ok(out);
    };
    for entry in dir.flatten() {
        let events = entry.path().join("events.jsonl");
        let Ok((meta, reader)) = read_header(&events) else {
            continue;
        };
        if meta.parent_session.as_deref() != Some(parent_id) {
            continue;
        }
        out.push(ThreadSummary {
            id: meta.session_id,
            title: meta.title.unwrap_or_default(),
            modified: reader.get_ref().metadata()?.modified()?,
        });
    }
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

pub struct ThreadSummary {
    pub id: String,
    pub title: String,
    pub modified: SystemTime,
}

/// Save a concise generated title for a session so `/resume` and window titles reuse it.
pub fn save_thread_title(home: &Path, session_id: &str, title: &str) -> Result<()> {
    let clean: String = title
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .trim_matches(['"', '\'', '`'])
        .trim_end_matches('.')
        .trim()
        .to_owned();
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
    let raw = fs::read_to_string(home.join("sessions").join(session_id).join("title.txt")).ok()?;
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

/// Cumulative token usage and call count recorded in `telemetry.sqlite` for `session_id`
/// (including any child subagent sessions). Used to seed `/usage` on `/resume`.
pub fn load_session_usage(home: &Path, session_id: &str) -> (TokenUsage, u64) {
    let db = home.join("telemetry.sqlite");
    if !db.is_file() {
        return (TokenUsage::default(), 0);
    }
    let Ok(conn) = Connection::open(&db) else {
        return (TokenUsage::default(), 0);
    };
    let mut ids = vec![session_id.to_owned()];
    if let Ok(children) = child_threads(home, session_id) {
        ids.extend(children.into_iter().map(|c| c.id));
    }
    let mut total = TokenUsage::default();
    let mut calls = 0u64;
    for id in ids {
        let Ok((inp, cached, out, reason, n)) = conn.query_row(
            "SELECT
                COALESCE(SUM(input_tokens), 0),
                COALESCE(SUM(cached_input_tokens), 0),
                COALESCE(SUM(output_tokens), 0),
                COALESCE(SUM(reasoning_tokens), 0),
                COUNT(*)
             FROM turn_telemetry
             WHERE session_id = ?1",
            params![id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                ))
            },
        ) else {
            continue;
        };
        total.input_tokens = total.input_tokens.saturating_add(inp.max(0) as u64);
        total.cached_input_tokens = total.cached_input_tokens.saturating_add(cached.max(0) as u64);
        total.output_tokens = total.output_tokens.saturating_add(out.max(0) as u64);
        total.reasoning_output_tokens =
            total.reasoning_output_tokens.saturating_add(reason.max(0) as u64);
        calls = calls.saturating_add(n.max(0) as u64);
    }
    (total, calls)
}

fn summarize(path: &Path, cwd: &Path) -> Result<Option<ThreadSummary>> {
    let (meta, reader) = read_header(&path.join("events.jsonl"))?;
    if meta.subagent
        || meta.cwd != cwd
        || path.file_name() != Some(meta.session_id.as_ref())
        || Uuid::parse_str(&meta.session_id).is_err()
    {
        return Ok(None);
    }
    let modified = reader.get_ref().metadata()?.modified()?;
    let saved_title = fs::read_to_string(path.join("title.txt"))
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    // Stop at the opening user message. Tool outputs can dwarf the rest of a thread.
    for line in reader.lines() {
        let event: serde_json::Value = serde_json::from_str(&line?)?;
        let item = &event["item"];
        if item["kind"] != "user" {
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
            modified,
        }));
    }
    Ok(None)
}

pub fn recent_threads(home: &Path, cwd: &Path) -> Result<Vec<ThreadSummary>> {
    let dir = home.join("sessions");
    if !dir.try_exists()? {
        return Ok(vec![]);
    }
    let mut threads: Vec<_> = fs::read_dir(dir)?
        .flatten()
        .filter_map(|e| summarize(&e.path(), cwd).ok().flatten())
        .collect();
    threads.sort_by_key(|t| std::cmp::Reverse(t.modified));
    Ok(threads)
}

fn read_words(path: &Path) -> Vec<crate::handoff::UserWords> {
    let Ok(s) = fs::read_to_string(path) else {
        return Vec::new();
    };
    s.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .map(|v| crate::handoff::UserWords {
            time: v["time"].as_str().unwrap_or("").to_string(),
            text: v["text"].as_str().unwrap_or("").to_string(),
        })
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
    let mut cut = MAX;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}… [{} bytes]", &s[..cut], s.len())
}

// `writeln!(file, "{}", value)` writes individual JSON fragments to the OS.
// Coalesce a single record, but don't defer persistence past this call.
fn write_json_line(file: &mut fs::File, record: &impl serde::Serialize) -> Result<()> {
    let mut bytes = serde_json::to_vec(record)?;
    bytes.push(b'\n');
    file.write_all(&bytes)?;
    Ok(())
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
            input_tokens INTEGER NOT NULL,
            cached_input_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            reasoning_tokens INTEGER NOT NULL,
            tool_calls INTEGER NOT NULL,
            tool_errors INTEGER NOT NULL,
            duplicate_reads INTEGER NOT NULL,
            wall_ms INTEGER NOT NULL,
            aborted INTEGER NOT NULL
        );",
    )?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_is_visible_to_other_readers_between_calls() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let store = SessionStore::open(home, None, home, "m", None).unwrap();
        let usage = TokenUsage { input_tokens: 5, ..Default::default() };
        for n in 1..=3 {
            store.record_turn_telemetry("m", "high", &usage, 1, 0, 0, 10, false).unwrap();
            let (total, calls) = load_session_usage(home, &store.session_id);
            assert_eq!((total.input_tokens, calls), (5 * n, n));
        }
    }

    #[test]
    fn legacy_pasted_notices_are_human_when_recorded_as_user_words() {
        let home = tempfile::tempdir().unwrap();
        let store = SessionStore::open(home.path(), None, home.path(), "m", None).unwrap();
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
        let store = SessionStore::open(home.path(), None, &cwd, "m", None).unwrap();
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
        let store = SessionStore::open(home.path(), None, &cwd, "m", None).unwrap();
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
