//! LIVE: does the backend accept `reasoning.effort` = ultra / persistent, and what changes?
//! Sends the same small puzzle at max (baseline), ultra and persistent: three tiny requests.
//!     cargo run -p chicken-core --example effort_probe
use chicken_core::types::{HistoryItem, ReasoningEffort, ReasoningSummaryMode};
use chicken_core::wire::{CodexModel, ModelClient, RequestConfig, WireEvent};
use std::time::Instant;
use tokio::sync::{mpsc, watch};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let history = vec![
        HistoryItem::Developer { text: "Answer briefly.".into() },
        HistoryItem::User {
            source: chicken_core::types::UserSource::Human,
            text: "A bat and a ball cost $1.10 in total. The bat costs $1.00 more than the ball. \
                   Three of these sets plus one extra ball: what is the total cost? Reply with just the number."
                .into(),
            images: vec![],
            audio: vec![],
            questions: vec![],
        },
    ];
    let model = CodexModel::new(reqwest::Client::new());
    for effort in [ReasoningEffort::Max, ReasoningEffort::Ultra, ReasoningEffort::Persistent] {
        let cfg = RequestConfig {
            model: chicken_core::types::DEFAULT_MODEL.into(),
            effort,
            summary_mode: ReasoningSummaryMode::Off,
            fast_tier: false,
            session_id: uuid::Uuid::now_v7().to_string(),
            tools: vec![],
        };
        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_c, cancel) = watch::channel(false);
        let text = tokio::spawn(async move {
            let mut s = String::new();
            while let Some(ev) = rx.recv().await {
                if let WireEvent::TextDelta { delta, .. } = ev {
                    s.push_str(&delta);
                }
            }
            s
        });
        let t = Instant::now();
        let res = model.stream_turn(&cfg, &history, tx, cancel).await;
        let answer = text.await.unwrap_or_default();
        match res {
            Ok(out) => println!(
                "{:<10} OK  {:>5.1}s  reasoning={:<5} output={:<5} answer={:?}",
                effort.as_wire(),
                t.elapsed().as_secs_f64(),
                out.usage.reasoning_output_tokens,
                out.usage.output_tokens,
                answer.trim()
            ),
            Err(e) => println!("{:<10} ERR {e:#}", effort.as_wire()),
        }
    }
    Ok(())
}
