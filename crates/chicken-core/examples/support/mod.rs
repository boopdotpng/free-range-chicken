//! Common request and text handling for the live wire probes.

use chicken_core::types::{
    AudioAttachment, HistoryItem, ReasoningEffort, ReasoningSummaryMode, UserSource,
};
use chicken_core::wire::{RequestConfig, WireEvent};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

pub fn user(text: &str, audio: Vec<AudioAttachment>) -> HistoryItem {
    HistoryItem::User {
        source: UserSource::Human,
        text: text.into(),
        images: vec![],
        audio,
        questions: vec![],
    }
}

pub fn config(effort: ReasoningEffort) -> RequestConfig {
    RequestConfig {
        model: chicken_core::types::DEFAULT_MODEL.into(),
        effort,
        summary_mode: ReasoningSummaryMode::Off,
        fast_tier: false,
        session_id: uuid::Uuid::now_v7().to_string(),
        tools: vec![],
        tool_choice: None,
    }
}

/// Print the answer as it arrives or collect it for a single report at the end.
pub fn text_stream(print: bool) -> (mpsc::UnboundedSender<WireEvent>, JoinHandle<String>) {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let reader = tokio::spawn(async move {
        let mut text = String::new();
        while let Some(ev) = rx.recv().await {
            if let WireEvent::TextDelta { delta, .. } = ev {
                if print {
                    print!("{delta}");
                } else {
                    text.push_str(&delta);
                }
            }
        }
        if print {
            println!();
        }
        text
    });
    (tx, reader)
}
