//! LIVE but free: how long the connection behind a first message takes, and whether an idle
//! socket answers a ping. Opens the WebSocket and sends no request, so it uses no quota.
//! Run with `cargo run -p chicken-core --example warm_probe`.
use chicken_core::wire::{CodexModel, ModelClient};
use std::time::Instant;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let http = reqwest::Client::new();
    let session = uuid::Uuid::now_v7().to_string();
    for round in 1..=3 {
        let wire = CodexModel::new(http.clone());
        let t = Instant::now();
        wire.warm(&session).await;
        let cold = t.elapsed().as_millis();
        let ready = wire.is_connected().await;
        let t = Instant::now();
        wire.warm(&session).await;
        println!("{round}: connect {cold} ms (ready: {ready}), idle check {} ms", t.elapsed().as_millis());
    }
    Ok(())
}
