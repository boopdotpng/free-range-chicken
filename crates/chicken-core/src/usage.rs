//! Subscription usage limits (from the Codex backend `/wham/usage`) and estimated API cost.

use crate::auth::{ORIGINATOR, load_credentials};
use crate::types::TokenUsage;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, Utc};
use serde::Deserialize;
use std::time::Duration;

const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq)]
pub struct RateWindow {
    pub used_percent: f64,
    pub limit_window_seconds: i64,
    pub reset_after_seconds: i64,
    pub reset_at: i64,
}

impl RateWindow {
    /// Percentage of the quota window remaining (`0.0..=100.0`).
    pub fn remaining_percent(&self) -> f64 {
        (100.0 - self.used_percent).clamp(0.0, 100.0)
    }

    /// Short human label for the window duration (`5h limit`, `Weekly`, etc.).
    pub fn label(&self) -> String {
        let secs = self.limit_window_seconds;
        if secs <= 0 {
            return "Limit".to_owned();
        }
        if secs == 7 * 86_400 {
            return "Weekly".to_owned();
        }
        if secs % 86_400 == 0 {
            return format!("{}d limit", secs / 86_400);
        }
        if secs % 3_600 == 0 {
            return format!("{}h limit", secs / 3_600);
        }
        format!("{}m limit", (secs / 60).max(1))
    }

    /// Concise human reset description (`resets in 2h 14m` or `resets Fri 18:00`).
    pub fn reset_label(&self) -> String {
        self.reset_label_from(Utc::now().timestamp())
    }

    pub fn reset_label_from(&self, now_ts: i64) -> String {
        let remaining = if self.reset_at > 0 {
            self.reset_at - now_ts
        } else {
            self.reset_after_seconds
        };
        if remaining <= 60 {
            return "resets soon".to_owned();
        }
        if remaining < 24 * 3_600 {
            let hours = remaining / 3_600;
            let mins = (remaining % 3_600) / 60;
            if hours > 0 && mins > 0 {
                return format!("resets in {hours}h {mins}m");
            }
            if hours > 0 {
                return format!("resets in {hours}h");
            }
            return format!("resets in {mins}m");
        }
        if self.reset_at > 0
            && let Some(dt) = DateTime::from_timestamp(self.reset_at, 0)
        {
            let local = dt.with_timezone(&Local);
            return format!("resets {}", local.format("%a %H:%M"));
        }
        let days = remaining / 86_400;
        let hours = (remaining % 86_400) / 3_600;
        if hours > 0 {
            format!("resets in {days}d {hours}h")
        } else {
            format!("resets in {days}d")
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct AdditionalLimit {
    pub name: String,
    pub primary: Option<RateWindow>,
    pub secondary: Option<RateWindow>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CreditsStatus {
    pub has_credits: bool,
    pub unlimited: bool,
    pub balance: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AccountUsage {
    pub plan_type: Option<String>,
    pub allowed: bool,
    pub limit_reached: bool,
    pub primary: Option<RateWindow>,
    pub secondary: Option<RateWindow>,
    pub additional: Vec<AdditionalLimit>,
    pub credits: Option<CreditsStatus>,
}

impl AccountUsage {
    pub fn plan_label(&self) -> Option<String> {
        let raw = self.plan_type.as_deref()?;
        let label = match raw.to_ascii_lowercase().as_str() {
            "plus" => "Plus",
            "prolite" => "Pro 100",
            "pro" => "Pro 200",
            "promax" => "Pro 500",
            "team" => "Team",
            "enterprise" => "Enterprise",
            "edu" => "Edu",
            "free" => "Free",
            "go" => "Go",
            "free_workspace" => "Workspace",
            "self_serve_business_prolite" | "self_serve_business_usage_based" => "Business",
            "" | "guest" | "unknown" => return None,
            other => return Some(other.to_owned()),
        };
        Some(label.to_owned())
    }
}

#[derive(Deserialize)]
struct RawUsagePayload {
    #[serde(default)]
    plan_type: Option<String>,
    #[serde(default)]
    rate_limit: Option<RawRateLimitDetails>,
    #[serde(default)]
    credits: Option<RawCredits>,
    #[serde(default)]
    additional_rate_limits: Option<Vec<RawAdditionalLimit>>,
}

#[derive(Deserialize)]
struct RawRateLimitDetails {
    #[serde(default = "yes")]
    allowed: bool,
    #[serde(default)]
    limit_reached: bool,
    #[serde(default)]
    primary_window: Option<RawWindow>,
    #[serde(default)]
    secondary_window: Option<RawWindow>,
}

fn yes() -> bool {
    true
}

#[derive(Deserialize)]
struct RawWindow {
    #[serde(default)]
    used_percent: f64,
    #[serde(default)]
    limit_window_seconds: i64,
    #[serde(default)]
    reset_after_seconds: i64,
    #[serde(default)]
    reset_at: i64,
}

impl From<RawWindow> for RateWindow {
    fn from(w: RawWindow) -> Self {
        Self {
            used_percent: w.used_percent,
            limit_window_seconds: w.limit_window_seconds,
            reset_after_seconds: w.reset_after_seconds,
            reset_at: w.reset_at,
        }
    }
}

#[derive(Deserialize)]
struct RawCredits {
    #[serde(default)]
    has_credits: bool,
    #[serde(default)]
    unlimited: bool,
    #[serde(default)]
    balance: Option<String>,
}

#[derive(Deserialize)]
struct RawAdditionalLimit {
    #[serde(default)]
    limit_name: String,
    #[serde(default)]
    rate_limit: Option<RawRateLimitDetails>,
}

/// Parse a `/wham/usage` JSON body into [`AccountUsage`].
pub fn parse_account_usage(body: &str) -> Result<AccountUsage> {
    let raw: RawUsagePayload =
        serde_json::from_str(body).context("failed to parse usage response")?;
    let (allowed, limit_reached, primary, secondary) = match raw.rate_limit {
        Some(rl) => (
            rl.allowed,
            rl.limit_reached,
            rl.primary_window.map(RateWindow::from),
            rl.secondary_window.map(RateWindow::from),
        ),
        None => (true, false, None, None),
    };
    let additional = raw
        .additional_rate_limits
        .unwrap_or_default()
        .into_iter()
        .filter_map(|a| {
            let rl = a.rate_limit?;
            if rl.primary_window.is_none() && rl.secondary_window.is_none() {
                return None;
            }
            Some(AdditionalLimit {
                name: a.limit_name,
                primary: rl.primary_window.map(RateWindow::from),
                secondary: rl.secondary_window.map(RateWindow::from),
            })
        })
        .collect();
    let credits = raw.credits.map(|c| CreditsStatus {
        has_credits: c.has_credits,
        unlimited: c.unlimited,
        balance: c.balance.filter(|b| !b.trim().is_empty()),
    });
    Ok(AccountUsage {
        plan_type: raw.plan_type,
        allowed,
        limit_reached,
        primary,
        secondary,
        additional,
        credits,
    })
}

/// Fetch live ChatGPT / Codex subscription rate-limit usage for the signed-in account.
pub async fn fetch_account_usage(http: &reqwest::Client) -> Result<AccountUsage> {
    let creds = load_credentials(http).await?;
    let resp = http
        .get(USAGE_URL)
        .timeout(FETCH_TIMEOUT)
        .header("Authorization", format!("Bearer {}", creds.access_token))
        .header("ChatGPT-Account-Id", &creds.account_id)
        .header("originator", ORIGINATOR)
        .header("Accept", "application/json")
        .send()
        .await
        .context("could not reach Codex usage endpoint")?;
    let status = resp.status();
    let body = resp.text().await.context("failed reading usage response")?;
    if !status.is_success() {
        bail!("usage endpoint returned HTTP {}", status.as_u16());
    }
    let mut usage = parse_account_usage(&body)?;
    if usage.plan_type.is_none() {
        usage.plan_type = creds.plan_type;
    }
    Ok(usage)
}

/// Reference API pricing in USD per 1M tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPricing {
    pub input_per_m: f64,
    pub cached_per_m: f64,
    pub output_per_m: f64,
}

/// Best-effort API rate lookup by model slug for cost estimates.
pub fn model_pricing(slug: &str) -> ModelPricing {
    let s = slug.to_ascii_lowercase();
    if s.contains("nano") {
        ModelPricing {
            input_per_m: 0.05,
            cached_per_m: 0.005,
            output_per_m: 0.40,
        }
    } else if s.contains("mini") || s.contains("spark") || s.contains("luna") {
        ModelPricing {
            input_per_m: 0.25,
            cached_per_m: 0.025,
            output_per_m: 2.00,
        }
    } else if s.contains("-pro") {
        ModelPricing {
            input_per_m: 15.00,
            cached_per_m: 1.50,
            output_per_m: 120.00,
        }
    } else if s.starts_with("gpt-5.4") || s.starts_with("gpt-6") {
        ModelPricing {
            input_per_m: 2.50,
            cached_per_m: 0.25,
            output_per_m: 15.00,
        }
    } else if s.starts_with("gpt-5.3") || s.starts_with("gpt-5.2") {
        ModelPricing {
            input_per_m: 1.75,
            cached_per_m: 0.175,
            output_per_m: 14.00,
        }
    } else if s.starts_with("gpt-5") {
        ModelPricing {
            input_per_m: 1.25,
            cached_per_m: 0.125,
            output_per_m: 10.00,
        }
    } else {
        ModelPricing {
            input_per_m: 2.50,
            cached_per_m: 0.25,
            output_per_m: 15.00,
        }
    }
}

/// Estimated API-equivalent cost in USD for `usage` on `slug`.
///
/// On the Responses API, `input_tokens` includes `cached_input_tokens`, and `output_tokens`
/// includes `reasoning_output_tokens`.
pub fn estimate_api_cost(slug: &str, usage: &TokenUsage, fast: bool) -> f64 {
    let p = model_pricing(slug);
    let fresh_input = usage.input_tokens.saturating_sub(usage.cached_input_tokens) as f64;
    let cached_input = usage.cached_input_tokens as f64;
    let output = usage.output_tokens as f64;
    let base = (fresh_input * p.input_per_m
        + cached_input * p.cached_per_m
        + output * p.output_per_m)
        / 1_000_000.0;
    if fast { base * 2.0 } else { base }
}

/// Format a USD estimate cleanly (`$0.00`, `$0.04`, `$1.28`, `$12.40`).
pub fn format_usd(amount: f64) -> String {
    if amount <= 0.0 {
        "$0.00".to_owned()
    } else if amount < 0.01 {
        format!("${amount:.4}")
    } else {
        format!("${amount:.2}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_wham_usage_payload() {
        let json = r#"{
            "plan_type": "pro",
            "rate_limit": {
                "allowed": true,
                "limit_reached": false,
                "primary_window": {
                    "used_percent": 18,
                    "limit_window_seconds": 18000,
                    "reset_after_seconds": 8040,
                    "reset_at": 1767051234
                },
                "secondary_window": {
                    "used_percent": 29,
                    "limit_window_seconds": 604800,
                    "reset_after_seconds": 345600,
                    "reset_at": 1767388794
                }
            },
            "credits": {
                "has_credits": true,
                "unlimited": false,
                "balance": "14.50"
            },
            "additional_rate_limits": [
                {
                    "limit_name": "GPT-5.3-Codex-Spark",
                    "metered_feature": "codex_bengalfox",
                    "rate_limit": {
                        "allowed": true,
                        "limit_reached": false,
                        "primary_window": {
                            "used_percent": 5,
                            "limit_window_seconds": 18000,
                            "reset_after_seconds": 3600,
                            "reset_at": 1767046800
                        }
                    }
                }
            ]
        }"#;
        let u = parse_account_usage(json).unwrap();
        assert_eq!(u.plan_label().as_deref(), Some("Pro 200"));
        assert!(u.allowed && !u.limit_reached);
        let p = u.primary.as_ref().unwrap();
        assert_eq!(p.label(), "5h limit");
        assert_eq!(p.remaining_percent(), 82.0);
        assert_eq!(p.reset_label_from(1767051234 - 8040), "resets in 2h 14m");
        let s = u.secondary.as_ref().unwrap();
        assert_eq!(s.label(), "Weekly");
        assert_eq!(s.remaining_percent(), 71.0);
        assert_eq!(u.additional.len(), 1);
        assert_eq!(u.additional[0].name, "GPT-5.3-Codex-Spark");
        let c = u.credits.as_ref().unwrap();
        assert!(c.has_credits && !c.unlimited);
        assert_eq!(c.balance.as_deref(), Some("14.50"));
    }

    #[test]
    fn estimates_api_cost_with_cache_and_fast_tier() {
        let usage = TokenUsage {
            input_tokens: 1_000_000,
            cached_input_tokens: 800_000,
            output_tokens: 100_000,
            reasoning_output_tokens: 40_000,
            total_tokens: 1_100_000,
            ..Default::default()
        };
        // 200k fresh @ $2.50 = $0.50; 800k cached @ $0.25 = $0.20; 100k out @ $15.00 = $1.50
        let cost = estimate_api_cost("gpt-6.3-astra", &usage, false);
        assert!((cost - 2.20).abs() < 1e-6, "got {cost}");
        let fast_cost = estimate_api_cost("gpt-6.3-astra", &usage, true);
        assert!((fast_cost - 4.40).abs() < 1e-6, "got {fast_cost}");
        assert_eq!(format_usd(cost), "$2.20");
    }
}
