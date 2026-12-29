//! The models this ChatGPT account can use, from the Codex backend's catalog.
//!
//! `GET https://chatgpt.com/backend-api/codex/models?client_version=…` lists every model with
//! its context window, effort levels and input modalities. They all speak the same Responses
//! API, so everything in chicken applies to each of them. The catalog is cached in
//! `~/.chicken/models.json` so startup never waits on it.

use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth::{load_credentials, ORIGINATOR};
use crate::types::ReasoningEffort;

const CATALOG_URL: &str = "https://chatgpt.com/backend-api/codex/models";
/// The catalog is versioned by client; this is the Codex release whose catalog we parse.
const CLIENT_VERSION: &str = "0.180.0";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub slug: String,
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    /// Usable input tokens; also chicken's ceiling for this model.
    pub context_window: u64,
    pub efforts: Vec<ReasoningEffort>,
    pub default_effort: ReasoningEffort,
    /// e.g. text, image, audio.
    #[serde(default)]
    pub input_modalities: Vec<String>,
    /// Offers the priority ("fast") service tier.
    #[serde(default)]
    pub fast: bool,
    /// Shown in pickers (the catalog hides some internal models).
    #[serde(default = "yes")]
    pub listed: bool,
}

fn yes() -> bool {
    true
}

impl ModelInfo {
    /// The model chicken was built and measured against.
    pub fn default_model() -> Self {
        Self {
            slug: crate::types::DEFAULT_MODEL.into(),
            display_name: "GPT-6.3-Astra".into(),
            description: String::new(),
            context_window: crate::types::DEFAULT_CONTEXT_WINDOW,
            efforts: vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::Xhigh,
                ReasoningEffort::Max,
            ],
            default_effort: ReasoningEffort::High,
            input_modalities: vec!["text".into(), "image".into(), "audio".into()],
            fast: true,
            listed: true,
        }
    }

    pub fn accepts(&self, modality: &str) -> bool {
        self.input_modalities.iter().any(|m| m == modality)
    }

    /// The effort to use on this model: `wanted` if it supports it, else the closest one it does.
    pub fn clamp_effort(&self, wanted: ReasoningEffort) -> ReasoningEffort {
        if self.efforts.contains(&wanted) || self.efforts.is_empty() {
            return wanted;
        }
        let rank = |e: ReasoningEffort| e as i32;
        *self
            .efforts
            .iter()
            .min_by_key(|e| (rank(**e) - rank(wanted)).abs())
            .unwrap_or(&self.default_effort)
    }
}

/// Parses one catalog entry; entries we can't use are skipped.
fn parse_model(m: &Value) -> Option<ModelInfo> {
    let slug = m.get("slug")?.as_str()?.to_string();
    let efforts: Vec<ReasoningEffort> = m["supported_reasoning_levels"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|l| l["effort"].as_str().and_then(ReasoningEffort::from_str_loose))
        // The catalog lists Codex harness modes too; the API rejects them as reasoning efforts.
        .filter(|e| e.is_api_level())
        .collect();
    let default_effort = m["default_reasoning_level"]
        .as_str()
        .and_then(ReasoningEffort::from_str_loose)
        .unwrap_or(ReasoningEffort::High);
    let fast = m["service_tiers"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|t| t["id"] == "priority");
    Some(ModelInfo {
        display_name: m["display_name"].as_str().unwrap_or(&slug).to_string(),
        description: m["description"].as_str().unwrap_or("").to_string(),
        context_window: m["context_window"].as_u64().unwrap_or(crate::types::DEFAULT_CONTEXT_WINDOW),
        efforts,
        default_effort,
        input_modalities: m["input_modalities"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(String::from))
            .collect(),
        fast,
        listed: m["visibility"].as_str() != Some("hide"),
        slug,
    })
}

pub fn parse_catalog(body: &Value) -> Vec<ModelInfo> {
    body["models"].as_array().into_iter().flatten().filter_map(parse_model).collect()
}

/// The last catalog fetched, or just the default model.
pub fn cached_catalog(home: &Path) -> Vec<ModelInfo> {
    std::fs::read_to_string(home.join("models.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<ModelInfo>>(&s).ok())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec![ModelInfo::default_model()])
}

/// Fetches the catalog for this account and caches it.
pub async fn fetch_catalog(http: &reqwest::Client, home: &Path) -> Result<Vec<ModelInfo>> {
    let creds = load_credentials(http).await?;
    let resp = http
        .get(CATALOG_URL)
        .query(&[("client_version", CLIENT_VERSION)])
        .header("Authorization", format!("Bearer {}", creds.access_token))
        .header("chatgpt-account-id", &creds.account_id)
        .header("originator", ORIGINATOR)
        .send()
        .await?
        .error_for_status()
        .context("model catalog request failed")?;
    let body: Value = resp.json().await?;
    let models = parse_catalog(&body);
    anyhow::ensure!(!models.is_empty(), "the model catalog was empty");
    let _ = std::fs::write(home.join("models.json"), serde_json::to_string_pretty(&models)?);
    Ok(models)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_catalog_entries() {
        let body = json!({"models": [
            {"slug": "gpt-6.2-sol", "display_name": "GPT-6.2-Sol", "visibility": "list",
             "context_window": 500000, "default_reasoning_level": "medium",
             "supported_reasoning_levels": [{"effort": "low"}, {"effort": "medium"}, {"effort": "ultra"}],
             "input_modalities": ["text", "image"], "service_tiers": [{"id": "priority"}]},
            {"slug": "codex-auto-review", "visibility": "hide", "context_window": 272000},
            {"display_name": "no slug"}
        ]});
        let m = parse_catalog(&body);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].context_window, 500_000);
        assert_eq!(m[0].efforts, vec![ReasoningEffort::Low, ReasoningEffort::Medium], "ultra is a Codex mode, not an API level");
        assert_eq!(m[0].default_effort, ReasoningEffort::Medium);
        assert!(m[0].fast && m[0].listed && !m[0].accepts("audio"));
        assert!(!m[1].listed);
    }

    #[test]
    fn clamps_effort_to_what_the_model_supports() {
        let mut m = ModelInfo::default_model();
        m.efforts = vec![ReasoningEffort::Low, ReasoningEffort::High];
        assert_eq!(m.clamp_effort(ReasoningEffort::Medium), ReasoningEffort::Low);
        assert_eq!(m.clamp_effort(ReasoningEffort::Max), ReasoningEffort::High);
        assert_eq!(m.clamp_effort(ReasoningEffort::High), ReasoningEffort::High);
    }
}
