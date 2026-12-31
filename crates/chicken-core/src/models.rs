//! Model catalogs for Chicken's backends:
//! - Codex (ChatGPT OAuth Responses API): cached in `~/.chicken/models.json`.
//! - Antigravity (`agy acp`, Gemini models only): cached in `~/.chicken/models_antigravity.json`.
//! - Claude (`claude-agent-acp`): cached in `~/.chicken/models_claude.json`.
//!
//! All share [`ModelInfo`] so `/model`, effort cycling, and the footer stay provider-agnostic.

use std::path::Path;

use anyhow::{Context, Result};
use chicken_acp::DiscoveredModel;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::auth::load_credentials;
use crate::types::ReasoningEffort;

const CATALOG_URL: &str = "https://chatgpt.com/backend-api/codex/models";
/// The catalog is versioned by client; this is the Codex release whose catalog we parse.
const CLIENT_VERSION: &str = "0.180.0";

/// Which backend serves a model.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    #[default]
    Codex,
    Antigravity,
    Claude,
}

impl ProviderKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
            Self::Claude => "Claude",
        }
    }
}

/// Capabilities exposed by a backend so the UI gates features cleanly without provider hacks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackendCapabilities {
    pub fast_tier: bool,
    pub btw: bool,
    pub subagent_dock: bool,
    pub local_fence: bool,
    pub loops: bool,
}

impl ProviderKind {
    pub fn capabilities(self) -> BackendCapabilities {
        match self {
            Self::Codex => BackendCapabilities {
                fast_tier: true,
                btw: true,
                subagent_dock: true,
                local_fence: true,
                loops: true,
            },
            Self::Antigravity => BackendCapabilities {
                fast_tier: false,
                btw: true,
                subagent_dock: false,
                local_fence: false,
                loops: true,
            },
            Self::Claude => BackendCapabilities {
                fast_tier: true,
                btw: true,
                subagent_dock: true,
                local_fence: false,
                loops: true,
            },
        }
    }
}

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
    /// Which backend owns this model (defaults to Codex for older cached catalogs).
    #[serde(default)]
    pub provider: ProviderKind,
    /// For ACP models: the `configOptions` ID for thinking level (e.g. `"thought_level"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thought_config_id: Option<String>,
}

fn yes() -> bool {
    true
}

impl ModelInfo {
    /// The default Codex model chicken was built and measured against.
    pub fn default_model() -> Self {
        Self {
            slug: crate::types::DEFAULT_MODEL.into(),
            display_name: "GPT-6.3-Astra".into(),
            description: String::new(),
            context_window: crate::types::DEFAULT_CONTEXT_WINDOW,
            efforts: ReasoningEffort::API_LEVELS.to_vec(),
            default_effort: ReasoningEffort::High,
            input_modalities: vec!["text".into(), "image".into(), "audio".into()],
            fast: true,
            listed: true,
            provider: ProviderKind::Codex,
            thought_config_id: None,
        }
    }

    /// A saved thread's model that is in no catalog any more.
    pub fn unlisted(slug: &str, display_name: String, provider: ProviderKind) -> Self {
        Self {
            slug: slug.to_owned(),
            display_name,
            description: String::new(),
            context_window: match provider {
                ProviderKind::Codex => crate::types::DEFAULT_CONTEXT_WINDOW,
                ProviderKind::Antigravity | ProviderKind::Claude => 1_000_000,
            },
            efforts: ReasoningEffort::API_LEVELS.to_vec(),
            default_effort: ReasoningEffort::High,
            input_modalities: vec!["text".into(), "image".into(), "audio".into()],
            fast: provider == ProviderKind::Codex,
            listed: true,
            provider,
            thought_config_id: None,
        }
    }

    pub fn from_discovered(m: &DiscoveredModel, provider: ProviderKind) -> Self {
        let mut efforts: Vec<ReasoningEffort> = m
            .thought_levels
            .iter()
            .filter_map(|lvl| ReasoningEffort::from_str_loose(lvl))
            .collect();
        efforts.dedup();
        let default_effort = m
            .default_thought_level
            .as_deref()
            .and_then(ReasoningEffort::from_str_loose)
            .or_else(|| {
                efforts
                    .contains(&ReasoningEffort::High)
                    .then_some(ReasoningEffort::High)
            })
            .or_else(|| efforts.first().copied())
            .unwrap_or(ReasoningEffort::High);
        let mut input_modalities = vec!["text".to_owned()];
        if m.supports_image {
            input_modalities.push("image".to_owned());
        }
        if m.supports_audio {
            input_modalities.push("audio".to_owned());
        }
        Self {
            slug: m.slug.clone(),
            display_name: m.display_name.clone(),
            description: m.description.clone(),
            context_window: m.context_window,
            efforts,
            default_effort,
            input_modalities,
            fast: m.fast,
            listed: true,
            provider,
            thought_config_id: m.thought_config_id.clone(),
        }
    }

    pub fn capabilities(&self) -> BackendCapabilities {
        self.provider.capabilities()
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

/// Parses one Codex catalog entry; entries we can't use are skipped.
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
        context_window: m["context_window"]
            .as_u64()
            .unwrap_or(crate::types::DEFAULT_CONTEXT_WINDOW),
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
        provider: ProviderKind::Codex,
        thought_config_id: None,
        slug,
    })
}

pub fn parse_catalog(body: &Value) -> Vec<ModelInfo> {
    body["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(parse_model)
        .collect()
}

/// The last Codex catalog fetched, or just the default model.
pub fn cached_catalog(home: &Path) -> Vec<ModelInfo> {
    std::fs::read_to_string(home.join("models.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<ModelInfo>>(&s).ok())
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| vec![ModelInfo::default_model()])
}

/// The last Antigravity (Gemini-only) catalog fetched, or empty if never probed.
pub fn cached_antigravity_catalog(home: &Path) -> Vec<ModelInfo> {
    std::fs::read_to_string(home.join("models_antigravity.json"))
        .ok()
        .and_then(|s| serde_json::from_str::<Vec<ModelInfo>>(&s).ok())
        .unwrap_or_default()
        .into_iter()
        .filter(|m| chicken_acp::is_gemini_model(&m.slug, &m.display_name))
        .map(|mut m| {
            m.provider = ProviderKind::Antigravity;
            m
        })
        .collect()
}

/// Persist the Antigravity (Gemini-only) catalog cache.
pub fn save_antigravity_catalog(home: &Path, models: &[ModelInfo]) -> Result<()> {
    std::fs::create_dir_all(home)?;
    std::fs::write(
        home.join("models_antigravity.json"),
        serde_json::to_string_pretty(models)?,
    )?;
    Ok(())
}

/// The last Claude catalog fetched, or empty if never probed.
pub fn cached_claude_catalog(home: &Path) -> Vec<ModelInfo> {
    std::fs::read_to_string(home.join("models_claude.json"))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Lists the signed-in account's Claude models through the adapter, and caches them.
pub async fn fetch_claude_catalog(cwd: &Path, home: &Path) -> Result<Vec<ModelInfo>> {
    let found = chicken_acp::claude::discover_models(home, cwd).await?;
    anyhow::ensure!(!found.is_empty(), "the Claude adapter listed no models");
    let models: Vec<ModelInfo> = found
        .iter()
        .map(|m| ModelInfo::from_discovered(m, ProviderKind::Claude))
        .collect();
    std::fs::create_dir_all(home)?;
    std::fs::write(home.join("models_claude.json"), serde_json::to_string_pretty(&models)?)?;
    Ok(models)
}

/// Merge the backends' catalogs in order (deduping by slug).
pub fn merge_catalogs(catalogs: impl IntoIterator<Item = Vec<ModelInfo>>) -> Vec<ModelInfo> {
    let mut out: Vec<ModelInfo> = Vec::new();
    for m in catalogs.into_iter().flatten() {
        if !out.iter().any(|existing| existing.slug == m.slug) {
            out.push(m);
        }
    }
    out
}

/// Every backend's cached catalog.
pub fn cached_all_catalog(home: &Path) -> Vec<ModelInfo> {
    merge_catalogs([
        cached_catalog(home),
        cached_antigravity_catalog(home),
        cached_claude_catalog(home),
    ])
}

/// Fetches the Codex catalog for this account and caches it.
pub async fn fetch_catalog(http: &reqwest::Client, home: &Path) -> Result<Vec<ModelInfo>> {
    let creds = load_credentials(http).await?;
    let resp = creds
        .apply_headers(
            http.get(CATALOG_URL)
                .query(&[("client_version", CLIENT_VERSION)]),
        )
        .send()
        .await?
        .error_for_status()
        .context("model catalog request failed")?;
    let body: Value = resp.json().await?;
    let models = parse_catalog(&body);
    anyhow::ensure!(!models.is_empty(), "the model catalog was empty");
    let _ = std::fs::create_dir_all(home);
    let _ = std::fs::write(
        home.join("models.json"),
        serde_json::to_string_pretty(&models)?,
    );
    Ok(models)
}

/// Fetches the Antigravity (Gemini-only) catalog via `agy acp` and caches it.
pub async fn fetch_antigravity_catalog(cwd: &Path, home: &Path) -> Result<Vec<ModelInfo>> {
    let discovered = chicken_acp::antigravity::discover_gemini_models(cwd).await?;
    anyhow::ensure!(!discovered.is_empty(), "no Gemini models advertised by agy acp");
    let models: Vec<ModelInfo> = discovered
        .iter()
        .map(|m| ModelInfo::from_discovered(m, ProviderKind::Antigravity))
        .collect();
    let _ = save_antigravity_catalog(home, &models);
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
        assert_eq!(
            m[0].efforts,
            vec![ReasoningEffort::Low, ReasoningEffort::Medium],
            "ultra is a Codex mode, not an API level"
        );
        assert_eq!(m[0].default_effort, ReasoningEffort::Medium);
        assert!(m[0].fast && m[0].listed && !m[0].accepts("audio"));
        assert_eq!(m[0].provider, ProviderKind::Codex);
        assert!(!m[1].listed);
    }

    #[test]
    fn converts_discovered_gemini_model_cleanly() {
        let d = DiscoveredModel {
            fast: false,
            slug: "gemini-4-neon".into(),
            display_name: "Gemini 4 Neon".into(),
            description: "Reasoning model".into(),
            thought_config_id: Some("thought_level".into()),
            thought_levels: vec!["low".into(), "medium".into(), "high".into(), "xhigh".into()],
            default_thought_level: Some("high".into()),
            supports_image: true,
            supports_audio: true,
            context_window: 1_000_000,
        };
        let info = ModelInfo::from_discovered(&d, ProviderKind::Antigravity);
        assert_eq!(info.provider, ProviderKind::Antigravity);
        assert_eq!(info.thought_config_id.as_deref(), Some("thought_level"));
        assert_eq!(
            info.efforts,
            vec![
                ReasoningEffort::Low,
                ReasoningEffort::Medium,
                ReasoningEffort::High,
                ReasoningEffort::Xhigh
            ]
        );
        assert_eq!(info.default_effort, ReasoningEffort::High);
        assert!(info.accepts("image") && info.accepts("audio"));
        assert!(!info.fast);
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
