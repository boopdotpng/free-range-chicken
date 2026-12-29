//! One-shot LIVE probe: does the Codex backend accept an `input_audio` content part?
//!
//! Makes exactly one real model request (no tools, effort low) using your stored credentials.
//!
//!     cargo run -p chicken-core --example audio_probe              # synthesized 2 s 440 Hz tone
//!     cargo run -p chicken-core --example audio_probe -- clip.wav  # your own WAV
//!
//! Speech on macOS:
//!     say -o /tmp/probe.aiff "testing one two three"
//!     afconvert -f WAVE -d LEI16@24000 -c 1 /tmp/probe.aiff /tmp/probe.wav
//!
//! Prints the streamed text, or the exact error the backend returned.

use base64::Engine as _;
use chicken_core::types::{AudioAttachment, HistoryItem, ReasoningEffort, ReasoningSummaryMode};
use chicken_core::wire::{CodexModel, ModelClient, RequestConfig, WireEvent};
use tokio::sync::{mpsc, watch};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let (wav, path) = match std::env::args().nth(1) {
        Some(p) => (std::fs::read(&p)?, Some(p.into())),
        None => (sine_wav(440.0, 2.0, 24_000), None),
    };
    // 44-byte canonical header assumed for the duration estimate only.
    let byte_rate = u32::from_le_bytes(wav[28..32].try_into()?).max(1) as u64;
    let duration_ms = (wav.len() as u64).saturating_sub(44) * 1000 / byte_rate;
    let audio = AudioAttachment {
        format: "wav".into(),
        data_base64: base64::engine::general_purpose::STANDARD.encode(&wav),
        duration_ms,
        path,
    };

    let history = vec![
        HistoryItem::Developer {
            text: "You are a concise assistant.".into(),
        },
        HistoryItem::User {
            source: chicken_core::types::UserSource::Human,
            text: "Describe this audio in one sentence.".into(),
            images: vec![],
            audio: vec![audio],
            questions: vec![],
        },
    ];
    let mut shown = history[1].to_wire_value();
    shown["content"][1]["input_audio"]["data"] = format!("<{} bytes base64>", wav.len()).into();
    eprintln!(
        "user item sent:\n{}\n",
        serde_json::to_string_pretty(&shown)?
    );

    let cfg = RequestConfig {
        model: chicken_core::types::DEFAULT_MODEL.into(),
        effort: ReasoningEffort::Low,
        summary_mode: ReasoningSummaryMode::Off,
        fast_tier: false,
        session_id: uuid::Uuid::now_v7().to_string(),
        tools: vec![],
    };
    let model = CodexModel::new(reqwest::Client::new());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (_cancel_tx, cancel_rx) = watch::channel(false);
    let printer = tokio::spawn(async move {
        while let Some(ev) = rx.recv().await {
            if let WireEvent::TextDelta { delta, .. } = ev {
                print!("{delta}");
            }
        }
        println!();
    });
    let result = model.stream_turn(&cfg, &history, tx, cancel_rx).await;
    let _ = printer.await;
    match result {
        Ok(out) => eprintln!(
            "\nOK: input_tokens={} output_tokens={}",
            out.usage.input_tokens, out.usage.output_tokens
        ),
        Err(e) => {
            eprintln!("\nERROR: {e:#}");
            std::process::exit(1);
        }
    }
    Ok(())
}

fn sine_wav(hz: f32, secs: f32, rate: u32) -> Vec<u8> {
    let n = (secs * rate as f32) as usize;
    let data_len = (n * 2) as u32;
    let mut out = Vec::with_capacity(44 + n * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for i in 0..n {
        let t = i as f32 / rate as f32;
        let s = (t * hz * std::f32::consts::TAU).sin() * 0.3;
        out.extend_from_slice(&((s * i16::MAX as f32) as i16).to_le_bytes());
    }
    out
}
