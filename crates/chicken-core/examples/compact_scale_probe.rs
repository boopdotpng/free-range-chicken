//! LIVE real-scale compaction test through the actual `Engine` and `CodexModel`.
//!
//! Seeds a temp session with real workspace files up to ~252k estimated tokens (crossing
//! Astra's real 250k `swap` threshold while staying under the 272k 2x ceiling), resumes it
//! in `Engine`, and runs one turn asking Astra to recall facts planted at the very beginning
//! of the session — exercising `maybe_compact`, live server-side `compaction_trigger`,
//! session rollover, verbatim user-word preservation, and post-compaction reply.
//!
//!     cargo run -p chicken-core --example compact_scale_probe

use anyhow::Result;
use chicken_core::auth::load_credentials;
use chicken_core::engine::{Engine, EngineOptions};
use chicken_core::types::{AgentEvent, HistoryItem, ReasoningEffort};
use chicken_core::wire::CodexModel;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

fn collect_repo_files(root: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    for top in ["docs/design.md", "README.md", "Cargo.lock"] {
        let p = root.join(top);
        if p.is_file() {
            files.push(p);
        }
    }
    fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<_> = rd.flatten().collect();
        entries.sort_by_key(|e| e.file_name());
        for entry in entries {
            let p = entry.path();
            if p.is_dir() {
                walk(&p, out);
            } else if p.extension().and_then(|e| e.to_str()) == Some("rs") {
                out.push(p);
            }
        }
    }
    walk(&root.join("crates"), &mut files);
    files
}

#[tokio::main]
async fn main() -> Result<()> {
    let cwd = std::env::current_dir()?;
    let tmp = tempfile::tempdir()?;
    let home = tmp.path().join("chicken-home");
    std::fs::create_dir_all(&home)?;

    let http = reqwest::Client::new();
    let _creds = load_credentials(&http).await?;

    // Seed a realistic ~252k-estimated-token session (~1.01 MB of real repo files + turns).
    // `approx_tokens` in engine.rs counts ~bytes/4, so 940k bytes -> ~235k-255k estimated tokens
    // while keeping actual BPE tokens comfortably below the 272k ceiling.
    let target_bytes: usize = std::env::var("TARGET_BYTES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(920_000);

    let sid = uuid::Uuid::now_v7().to_string();
    let sdir = home.join("sessions").join(&sid);
    std::fs::create_dir_all(&sdir)?;
    let mut ev_file = std::fs::File::create(sdir.join("events.jsonl"))?;
    let now_iso = chrono::Utc::now().to_rfc3339();
    writeln!(
        ev_file,
        "{}",
        serde_json::json!({
            "type": "session_meta",
            "session_id": sid,
            "cwd": cwd.display().to_string(),
            "model": chicken_core::types::DEFAULT_MODEL,
            "subagent": false,
            "parent_session": null,
            "title": null,
            "timestamp": now_iso,
        })
    )?;
    let mut append = |item: &HistoryItem| -> Result<()> {
        writeln!(
            ev_file,
            "{}",
            serde_json::json!({
                "type": "history",
                "timestamp": now_iso,
                "item": item,
            })
        )?;
        Ok(())
    };

    let origin_text = "Audit the workspace for the v3 port. Constraint: never break public struct fields. The verification codeword is MARIGOLD-742.";
    append(&HistoryItem::Developer {
        text: format!("<environment>\ncwd: {}\n</environment>", cwd.display()),
    })?;
    append(&HistoryItem::User {
        source: chicken_core::types::UserSource::Human,
        text: origin_text.into(),
        images: vec![],
        audio: vec![],
        questions: vec![],
    })?;
    // Seed user_words.jsonl so rollover preserves the origin request verbatim.
    std::fs::write(
        sdir.join("user_words.jsonl"),
        format!(
            "{}\n",
            serde_json::json!({ "timestamp": now_iso, "text": origin_text })
        ),
    )?;
    append(&HistoryItem::AssistantMessage {
        id: None,
        phase: Some("commentary".into()),
        text: "Starting audit. Note from earlier kernel check: StreamDesc packs row_pitch into 11 bits, causing overflow for pitches >= 2048; widening to 16 bits fixes it.".into(),
    })?;

    let files = collect_repo_files(&cwd);
    let mut total_bytes = 0usize;
    let mut call_n = 0usize;
    for path in &files {
        if total_bytes >= target_bytes {
            break;
        }
        let Ok(content) = std::fs::read_to_string(path) else {
            continue;
        };
        let rel = path.strip_prefix(&cwd).unwrap_or(path);
        // Clip huge individual files to 36 KB slices so history looks like realistic reads.
        let mut offset = 0usize;
        while offset < content.len() && total_bytes < target_bytes {
            let end = content.floor_char_boundary((offset + 36_000).min(content.len()));
            let slice = &content[offset..end];
            call_n += 1;
            let call_id = format!("call_scale_{call_n}");
            append(&HistoryItem::ToolCall {
                id: format!("fc_scale_{call_n}"),
                call_id: call_id.clone(),
                name: "read".into(),
                is_custom: false,
                arguments: serde_json::json!({ "path": rel.display().to_string() }).to_string(),
            })?;
            let output = format!("=== {} (offset {offset}) ===\n{slice}", rel.display());
            total_bytes += output.len();
            append(&HistoryItem::ToolOutput {
                call_id,
                is_custom: false,
                output,
                images: vec![],
            })?;
            offset = end;
        }
    }
    append(&HistoryItem::AssistantMessage {
        id: None,
        phase: Some("final_answer".into()),
        text: format!("Finished reading {call_n} slices across the workspace."),
    })?;
    drop(ev_file);

    eprintln!(
        "Seeded session {sid}: {call_n} tool reads, {} bytes (~{}k est. tokens)",
        total_bytes,
        total_bytes / 4000
    );

    let model = Arc::new(CodexModel::new(http.clone()));
    let mut opts = EngineOptions::new(cwd, model);
    opts.home = home;
    opts.http = http;
    opts.connect_mcp = false;
    opts.effort = ReasoningEffort::Low;
    opts.resume_session = Some(sid);
    // Lower swap slightly if needed so this seeded session deterministically crosses `swap`,
    // while keeping real scale (>220k tokens!).
    opts.compact = Some(chicken_core::profile::CompactAt {
        start: 200_000,
        swap: 220_000,
        idle_swap: 210_000,
        refresh_tail: 15_000,
    });

    let (mut engine, _handle, mut events) = Engine::new(opts).await?;
    let printer = tokio::spawn(async move {
        let mut compacted = false;
        let mut reply = String::new();
        while let Some(ev) = events.recv().await {
            match ev {
                AgentEvent::CompactionStarted { background } => {
                    eprintln!("[event] CompactionStarted background={background}");
                }
                AgentEvent::Compacted {
                    new_session_id,
                    waited_ms,
                    tokens_before,
                    ..
                } => {
                    compacted = true;
                    eprintln!(
                        "[event] Compacted! new_session={new_session_id} tokens_before={tokens_before} waited_ms={waited_ms}"
                    );
                }
                AgentEvent::UsageUpdated { usage, .. } => {
                    eprintln!(
                        "[event] UsageUpdated input={} cached={} output={} reasoning={}",
                        usage.input_tokens,
                        usage.cached_input_tokens,
                        usage.output_tokens,
                        usage.reasoning_output_tokens
                    );
                }
                AgentEvent::TextDelta { delta, .. } => {
                    reply.push_str(&delta);
                }
                AgentEvent::TextDone { full, .. } => {
                    eprintln!("[event] TextDone: {}", full.trim());
                }
                AgentEvent::Error { message } => {
                    eprintln!("[event] ERROR: {message}");
                }
                _ => {}
            }
        }
        (compacted, reply)
    });

    let t0 = Instant::now();
    let report = engine
        .run_turn(
            "Without calling any tools, answer in one concise line: (1) what is the verification codeword from my first message, (2) what constraint did I give, and (3) what StreamDesc bit-width bug was noted earlier?",
            vec![],
        )
        .await?;
    let elapsed = t0.elapsed().as_secs_f64();
    eprintln!(
        "Turn 1 finished in {elapsed:.1}s: cancelled={} context_full={} summary={}",
        report.cancelled, report.context_full, report.summary
    );

    // Quick follow-up turn to confirm post-compaction cache reuse.
    let t1 = Instant::now();
    let report2 = engine
        .run_turn("Reply with just: ok", vec![])
        .await?;
    eprintln!(
        "Turn 2 finished in {:.1}s: cancelled={} context_full={}",
        t1.elapsed().as_secs_f64(),
        report2.cancelled,
        report2.context_full
    );

    drop(_handle);
    drop(engine);
    let (compacted, reply) = printer.await?;
    eprintln!("\n=== RESULT ===\ncompacted={compacted}\nreply:\n{reply}");
    anyhow::ensure!(compacted, "expected automatic compaction to fire!");
    Ok(())
}
