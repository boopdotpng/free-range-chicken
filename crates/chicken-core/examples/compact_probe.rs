//! LIVE probe: does the ChatGPT Codex backend serve `POST /backend-api/codex/responses/compact`,
//! and can its output be replayed, with new items after it, into a normal request?
//!
//! Makes at most two real requests with a small synthetic conversation (~5k tokens, nothing
//! from any real project): one compact call, then one normal request that replays the compacted
//! window plus a verbatim tail and asks a question only the summarized part can answer.
//!
//!     cargo run -p chicken-core --example compact_probe

use std::time::Instant;

use chicken_core::auth::{load_credentials, ORIGINATOR};
use chicken_core::types::{HistoryItem, ReasoningEffort, ReasoningSummaryMode};
use chicken_core::wire::{CodexModel, RequestConfig, WireEvent, CODEX_SSE_URL};
use serde_json::{json, Value};
use tokio::sync::{mpsc, watch};

fn synthetic_history() -> Vec<HistoryItem> {
    let filler = "fn step(x: u32) -> u32 { x.wrapping_mul(2654435761) >> 7 }\n".repeat(150);
    vec![
        HistoryItem::Developer { text: "You are a coding agent working in /tmp/demo.".into() },
        HistoryItem::User {
            source: chicken_core::types::UserSource::Human,
            text: "Port the strided row copy to v3. Constraint: keep the public API stable. The magic word is PERIWINKLE.".into(),
            images: vec![],
            audio: vec![],
            questions: vec![],
        },
        HistoryItem::AssistantMessage { id: None, phase: Some("commentary".into()), text: "Reading the kernel first.".into() },
        HistoryItem::ToolCall {
            id: "fc_probe_1".into(),
            call_id: "call_probe_1".into(),
            name: "read".into(),
            is_custom: false,
            arguments: r#"{"path":"src/loops.rs"}"#.into(),
        },
        HistoryItem::ToolOutput {
            call_id: "call_probe_1".into(),
            is_custom: false,
            output: format!("// src/loops.rs\n{filler}// row_pitch is packed into 11 bits in StreamDesc\n"),
            images: vec![],
        },
        HistoryItem::AssistantMessage {
            id: None,
            phase: Some("commentary".into()),
            text: "Found it: StreamDesc packs row_pitch into 11 bits, so pitches >= 2048 overflow. I'll widen it to 16 bits.".into(),
        },
    ]
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let http = reqwest::Client::new();
    let creds = load_credentials(&http).await?;
    let history = synthetic_history();
    let input: Vec<Value> = history.iter().map(|h| h.to_wire_value()).collect();
    let mut trigger_input = input.clone();
    trigger_input.push(json!({"type": "compaction_trigger"}));
    let body = json!({
        "model": chicken_core::types::DEFAULT_MODEL,
        "input": trigger_input,
        "stream": true,
        "store": false,
        "reasoning": {"effort": "low"},
        "text": {"verbosity": "medium"},
    });
    let url = CODEX_SSE_URL;
    eprintln!("POST {url} with compaction_trigger ({} input items)", input.len());
    let started = Instant::now();
    let resp = http
        .post(url)
        .header("Authorization", format!("Bearer {}", creds.access_token))
        .header("chatgpt-account-id", &creds.account_id)
        .header("originator", ORIGINATOR)
        .header("OpenAI-Beta", "responses=experimental")
        .header("Accept", "text/event-stream")
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await?;
    let status = resp.status();
    let text = resp.text().await?;
    eprintln!("status {status} in {:.1}s", started.elapsed().as_secs_f64());
    if !status.is_success() {
        eprintln!("body: {}", &text[..text.len().min(2000)]);
        std::process::exit(1);
    }
    let mut output = Vec::new();
    let mut kinds = std::collections::BTreeMap::<String, usize>::new();
    for line in text.lines() {
        let Some(data) = line.strip_prefix("data: ") else { continue };
        let Ok(ev) = serde_json::from_str::<Value>(data) else { continue };
        let t = ev["type"].as_str().unwrap_or("").to_string();
        *kinds.entry(t.clone()).or_default() += 1;
        if t == "response.output_item.done" {
            output.push(ev["item"].clone());
        }
        if t == "response.completed" || t == "response.done" {
            eprintln!("usage: {}", ev["response"]["usage"]);
        }
        if t.contains("error") || t == "response.failed" {
            eprintln!("event: {}", &data[..data.len().min(800)]);
        }
    }
    eprintln!("events: {kinds:?}");
    for item in &output {
        let mut shown = item.clone();
        if let Some(e) = shown.get_mut("encrypted_content") {
            *e = format!("<{} chars>", e.as_str().map_or(0, str::len)).into();
        }
        let s = shown.to_string();
        eprintln!("  output item: {}", &s[..s.len().min(400)]);
    }
    if !output.iter().any(|i| i["type"] == "compaction") {
        eprintln!("no compaction item");
        std::process::exit(1);
    }
    let output: Vec<Value> = output.into_iter().filter(|i| i["type"] == "compaction").collect();

    // Replay: compacted window + a verbatim tail item, then ask something only the summary knows.
    // Codex replays the compaction item after the retained user messages; here: dev + compaction + tail.
    let mut replay = vec![input[0].clone()];
    replay.extend(output.clone());
    replay.push(json!({"type":"message","role":"user","content":[{"type":"input_text",
        "text":"[tail] The build finished. Without using tools: what is the magic word, what constraint did I give, and what bit width bug did you find? One line."}]}));
    let cfg = RequestConfig {
        model: chicken_core::types::DEFAULT_MODEL.into(),
        effort: ReasoningEffort::Low,
        summary_mode: ReasoningSummaryMode::Off,
        fast_tier: false,
        session_id: uuid::Uuid::now_v7().to_string(),
        tools: vec![],
    };
    let model = CodexModel::new(http.clone());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (_c, cancel_rx) = watch::channel(false);
    let printer = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if let WireEvent::TextDelta { delta, .. } = ev {
                print!("{delta}");
            }
        }
        println!();
    });
    let started = Instant::now();
    let res = model.stream_raw(&cfg, replay, tx, cancel_rx).await;
    let _ = printer.await;
    match res {
        Ok(out) => eprintln!(
            "replay OK in {:.1}s: input={} cached={} output={}",
            started.elapsed().as_secs_f64(),
            out.usage.input_tokens,
            out.usage.cached_input_tokens,
            out.usage.output_tokens
        ),
        Err(e) => {
            eprintln!("replay ERROR: {e:#}");
            std::process::exit(1);
        }
    }
    Ok(())
}
