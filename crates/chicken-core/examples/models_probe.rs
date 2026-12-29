//! LIVE: fetch the model catalog the ChatGPT Codex backend offers this account (metadata only,
//! no model request).    cargo run -p chicken-core --example models_probe
use chicken_core::auth::{load_credentials, ORIGINATOR};
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let http = reqwest::Client::new();
    let creds = load_credentials(&http).await?;
    let url = "https://chatgpt.com/backend-api/codex/models?client_version=0.180.0";
    let resp = http
        .get(url)
        .header("Authorization", format!("Bearer {}", creds.access_token))
        .header("chatgpt-account-id", &creds.account_id)
        .header("originator", ORIGINATOR)
        .send()
        .await?;
    let status = resp.status();
    let body = resp.text().await?;
    eprintln!("GET {url} -> {status}");
    let v: serde_json::Value = match serde_json::from_str(&body) {
        Ok(v) => v,
        Err(_) => {
            eprintln!("{}", &body[..body.len().min(600)]);
            return Ok(());
        }
    };
    for m in v["models"].as_array().into_iter().flatten() {
        let efforts: Vec<&str> = m["supported_reasoning_levels"].as_array().into_iter().flatten()
            .filter_map(|l| l["effort"].as_str()).collect();
        println!("{} | {} | {} | {:?} | {}", m["slug"], m["display_name"], m["visibility"], efforts, m["context_window"]);
    }
    Ok(())
}
