//! LIVE: does the backend accept `reasoning.effort` = ultra / persistent, and what changes?
//! Sends the same small puzzle at max (baseline), ultra and persistent: three tiny requests.
//!     cargo run -p chicken-core --example effort_probe
use chicken_core::types::{HistoryItem, ReasoningEffort};
use chicken_core::wire::{CodexModel, ModelClient};
use std::time::Instant;
use tokio::sync::watch;

mod support;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let history = vec![
        HistoryItem::Developer { text: "Answer briefly.".into() },
        support::user("A bat and a ball cost $1.10 in total. The bat costs $1.00 more than the ball. \
                   Three of these sets plus one extra ball: what is the total cost? Reply with just the number.", vec![]),
    ];
    let model = CodexModel::new(reqwest::Client::new());
    for effort in [ReasoningEffort::Max, ReasoningEffort::Ultra, ReasoningEffort::Persistent] {
        let cfg = support::config(effort);
        let (tx, text) = support::text_stream(false);
        let (_c, cancel) = watch::channel(false);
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
