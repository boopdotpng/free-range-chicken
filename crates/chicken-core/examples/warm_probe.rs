//! LIVE but free: how long the connection behind a first message takes, and whether an idle
//! socket answers a ping. Opens the WebSocket and sends no request, so it uses no quota.
//! Run with `cargo run -p chicken-core --example warm_probe`.
use chicken_core::auth::load_credentials;
use chicken_core::wire::CodexWireClient;
use std::time::Instant;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let http = reqwest::Client::new();
    let creds = load_credentials(&http).await?;
    let session = uuid::Uuid::now_v7().to_string();
    for round in 1..=3 {
        let wire = CodexWireClient::new(http.clone());
        let t = Instant::now();
        wire.warm(&creds, &session).await;
        let cold = t.elapsed().as_millis();
        let ready = wire.is_connected().await;
        let t = Instant::now();
        wire.warm(&creds, &session).await;
        println!("{round}: connect {cold} ms (ready: {ready}), idle check {} ms", t.elapsed().as_millis());
    }
    Ok(())
}
