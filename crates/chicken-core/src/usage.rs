//! Subscription usage limits (from the Codex backend `/wham/usage`) and estimated API cost.

use crate::auth::load_credentials;
use crate::types::TokenUsage;
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Local, Utc};
use serde::Deserialize;
use std::time::Duration;

const USAGE_URL: &str = "https://chatgpt.com/backend-api/wham/usage";
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct RateWindow {
    pub used_percent: f64,
    pub limit_window_seconds: i64,
    pub reset_after_seconds: i64,
    pub reset_at: i64,
}

impl Default for RateWindow {
    fn default() -> Self {
        Self {
            used_percent: 0.0,
            limit_window_seconds: 0,
            reset_after_seconds: 0,
            reset_at: 0,
        }
    }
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

#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(default)]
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
    credits: Option<CreditsStatus>,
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
    primary_window: Option<RateWindow>,
    #[serde(default)]
    secondary_window: Option<RateWindow>,
}

fn yes() -> bool {
    true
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
        Some(rl) => (rl.allowed, rl.limit_reached, rl.primary_window, rl.secondary_window),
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
                primary: rl.primary_window,
                secondary: rl.secondary_window,
            })
        })
        .collect();
    let credits = raw.credits.map(|mut c| {
        c.balance = c.balance.filter(|b| !b.trim().is_empty());
        c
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
    let resp = creds
        .apply_headers(http.get(USAGE_URL).timeout(FETCH_TIMEOUT))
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

/// Fetch live Antigravity (Gemini) subscription rate-limit usage via `agy usage --json`.
pub async fn fetch_antigravity_account_usage() -> Result<AccountUsage> {
    let limits = chicken_acp::fetch_antigravity_usage().await?;
    let to_window = |b: &chicken_acp::AntigravityQuotaBucket| RateWindow {
        used_percent: b.used_percent,
        limit_window_seconds: b.window_seconds,
        reset_after_seconds: 0,
        reset_at: b.reset_at,
    };
    let mut primary = None;
    let mut secondary = None;
    let mut additional = Vec::new();
    for b in &limits.buckets {
        if b.window_seconds == 5 * 3_600 && primary.is_none() {
            primary = Some(to_window(b));
        } else if b.window_seconds == 7 * 86_400 && secondary.is_none() {
            secondary = Some(to_window(b));
        } else if primary.is_none() {
            primary = Some(to_window(b));
        } else {
            additional.push(AdditionalLimit {
                name: b.label.clone(),
                primary: Some(to_window(b)),
                secondary: None,
            });
        }
    }
    let limit_reached = limits.buckets.iter().any(|b| b.used_percent >= 100.0);
    Ok(AccountUsage {
        plan_type: Some("Antigravity".to_owned()),
        allowed: !limit_reached,
        limit_reached,
        primary,
        secondary,
        additional,
        credits: None,
    })
}

/// Claude subscription limits, read through a running session.
pub async fn fetch_claude_account_usage(client: &chicken_acp::AcpClient) -> Result<AccountUsage> {
    let read = chicken_acp::claude::fetch_usage(client).await?;
    let mut usage = AccountUsage {
        plan_type: read.plan,
        allowed: true,
        limit_reached: false,
        primary: None,
        secondary: None,
        additional: Vec::new(),
        credits: None,
    };
    for limit in read.limits {
        let window = RateWindow {
            used_percent: limit.used_percent,
            limit_window_seconds: limit.window_seconds,
            reset_after_seconds: 0,
            reset_at: limit.reset_at,
        };
        match limit.name.as_str() {
            "five_hour" | "seven_day" => {
                usage.limit_reached |= limit.exceeded;
                let slot = if limit.name == "five_hour" { &mut usage.primary } else { &mut usage.secondary };
                *slot = Some(window);
            }
            _ => usage.additional.push(AdditionalLimit {
                name: limit.name,
                primary: Some(window),
                secondary: None,
            }),
        }
    }
    usage.allowed = !usage.limit_reached;
    Ok(usage)
}

/// API pricing in USD per 1M tokens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPricing {
    pub input_per_m: f64,
    pub cached_per_m: f64,
    pub cache_write_per_m: f64,
    pub output_per_m: f64,
}

/// Cumulative token usage, completed request count, and per-request estimated API cost
/// across a thread, its compactions, and its subagents.
#[derive(Debug, Clone, Default)]
pub struct SessionUsage {
    pub usage: TokenUsage,
    pub calls: u64,
    pub cost_usd: f64,
}

impl SessionUsage {
    pub fn record(&mut self, usage: &TokenUsage, model: &str, fast: bool) {
        self.usage.add_usage(usage);
        self.calls = self.calls.saturating_add(1);
        self.cost_usd += estimate_api_cost(model, usage, fast);
    }

    pub fn merge(&mut self, other: &Self) {
        self.usage.add_usage(&other.usage);
        self.calls = self.calls.saturating_add(other.calls);
        self.cost_usd += other.cost_usd;
    }
}

/// Published standard rates (input, cached input, output) by slug prefix, as of 2026-12-30.
/// A longer prefix comes before a shorter one that also matches.
///
/// - https://developers.openai.com/api/docs/pricing
/// - https://platform.claude.com/docs/en/about-claude/pricing
/// - https://ai.google.dev/gemini-api/docs/pricing
const PRICES: &[(&str, f64, f64, f64)] = &[
    ("gpt-6.3-astra", 8.00, 0.40, 40.00),
    ("gpt-6.2-astra", 8.00, 0.40, 40.00),
    ("gpt-6.2-sol", 2.00, 0.10, 10.00),
    ("gpt-6.1-sol", 2.00, 0.10, 10.00),
    ("gpt-6.1-terra", 1.00, 0.05, 5.00),
    ("gpt-6-astra", 10.00, 1.00, 50.00),
    ("gpt-6-sol", 2.00, 0.20, 10.00),
    ("gpt-6-luna", 0.10, 0.01, 0.50),
    ("gpt-5.6-sol", 5.00, 0.50, 30.00),
    ("gpt-5.6-terra", 2.00, 0.20, 12.00),
    ("gpt-5.6-luna", 0.20, 0.02, 1.20),
    ("gpt-5.5-pro", 30.00, 30.00, 180.00),
    ("gpt-5.5", 5.00, 0.50, 30.00),
    ("gpt-5.4-pro", 30.00, 30.00, 180.00),
    ("gpt-5.4-mini", 0.75, 0.075, 4.50),
    ("gpt-5.4-nano", 0.20, 0.02, 1.25),
    ("gpt-5.4", 2.50, 0.25, 15.00),
    ("gpt-5.2-pro", 21.00, 21.00, 168.00),
    ("gpt-5.2", 1.75, 0.175, 14.00),
    ("gpt-5.1", 1.25, 0.125, 10.00),
    ("claude-fable-5-2", 8.00, 0.20, 40.00),
    ("claude-fable-5-1", 10.00, 0.25, 50.00),
    ("claude-fable-5", 10.00, 1.00, 50.00),
    ("claude-opus-5-6", 4.00, 0.20, 20.00),
    ("claude-opus-5-5", 4.00, 0.20, 20.00),
    ("claude-opus-5", 5.00, 0.50, 25.00),
    ("claude-opus-4-8", 5.00, 0.50, 25.00),
    ("claude-opus-4-7", 5.00, 0.50, 25.00),
    ("claude-opus-4-6", 5.00, 0.50, 25.00),
    ("claude-opus-4-5", 5.00, 0.50, 25.00),
    ("claude-sonnet-5-6", 2.00, 0.10, 10.00),
    ("claude-sonnet-5-5", 2.00, 0.10, 10.00),
    ("claude-sonnet-5", 2.00, 0.20, 10.00),
    ("claude-sonnet-4", 3.00, 0.30, 15.00),
    ("claude-haiku-5-5", 0.10, 0.01, 0.50),
    ("claude-haiku-4-5", 1.00, 0.10, 5.00),
    ("gemini-4-carbon", 4.00, 0.20, 20.00),
    ("gemini-4-neon", 3.00, 0.15, 15.00),
    ("gemini-4-hydrogen", 1.50, 0.075, 7.50),
    ("gemini-helium", 1.50, 0.075, 7.50),
];

/// What one request with `input_tokens` of input pays on `slug`. `None` if the model has no
/// published price, such as Codex's internal ones.
pub fn model_pricing(slug: &str, input_tokens: u64) -> Option<ModelPricing> {
    let slug = slug.to_ascii_lowercase();
    let &(prefix, input, cached, output) = PRICES.iter().find(|p| slug.starts_with(p.0))?;
    // A request over the limit pays the higher rate for all of its tokens.
    let long_openai = ["gpt-6", "gpt-5.6", "gpt-5.5", "gpt-5.4"].iter().any(|p| prefix.starts_with(p))
        && !prefix.ends_with("-mini")
        && !prefix.ends_with("-nano");
    let (input_x, output_x) = match prefix {
        "claude-haiku-5-5" if input_tokens > 100_000 => (5.0, 5.0),
        _ if long_openai && input_tokens > 272_000 => (2.0, 1.5),
        _ => (1.0, 1.0),
    };
    // Claude Code writes the 1-hour cache; Codex the 30-minute one.
    let write_x = match prefix {
        p if p.starts_with("claude-") => 2.0,
        p if p.starts_with("gpt-6") || p.starts_with("gpt-5.6") => 1.25,
        _ => 1.0,
    };
    Some(ModelPricing {
        input_per_m: input * input_x,
        cached_per_m: cached * input_x,
        cache_write_per_m: input * input_x * write_x,
        output_per_m: output * output_x,
    })
}

/// Estimated API-equivalent cost in USD of one request on `slug`; 0 for an unpriced model.
///
/// `input_tokens` includes the cached and cache-written tokens, and `output_tokens` the
/// reasoning tokens. Fast tiers cost twice the standard rate, or 2.5 times on GPT-5.5.
pub fn estimate_api_cost(slug: &str, usage: &TokenUsage, fast: bool) -> f64 {
    let Some(p) = model_pricing(slug, usage.input_tokens) else { return 0.0 };
    let (cached, written) = (usage.cached_input_tokens, usage.cache_write_tokens);
    let plain = usage.input_tokens.saturating_sub(cached).saturating_sub(written);
    let base = (plain as f64 * p.input_per_m
        + cached as f64 * p.cached_per_m
        + written as f64 * p.cache_write_per_m
        + usage.output_tokens as f64 * p.output_per_m)
        / 1_000_000.0;
    match fast {
        true if slug.to_ascii_lowercase().starts_with("gpt-5.5") => base * 2.5,
        true => base * 2.0,
        false => base,
    }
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
            input_tokens: 200_000,
            cached_input_tokens: 150_000,
            cache_write_tokens: 40_000,
            output_tokens: 10_000,
            ..Default::default()
        };
        // 10k plain @ $8, 150k cached @ $0.40, 40k written @ $10, 10k out @ $40.
        let cost = estimate_api_cost("gpt-6.3-astra", &usage, false);
        assert!((cost - 0.94).abs() < 1e-9, "got {cost}");
        let fast = estimate_api_cost("gpt-6.3-astra", &usage, true);
        assert!((fast - 1.88).abs() < 1e-9, "got {fast}");
        assert_eq!(format_usd(cost), "$0.94");
        assert_eq!(estimate_api_cost("codex-auto-review", &usage, false), 0.0);
    }

    #[test]
    fn long_requests_pay_the_higher_rate() {
        let rates = |slug, n| {
            let p = model_pricing(slug, n).unwrap();
            (p.input_per_m, p.cached_per_m, p.output_per_m)
        };
        assert_eq!(rates("gpt-6.2-sol", 272_000), (2.0, 0.1, 10.0));
        assert_eq!(rates("gpt-6.2-sol", 272_001), (4.0, 0.2, 15.0));
        assert_eq!(rates("claude-haiku-5-5", 100_001), (0.5, 0.05, 2.5));
        assert_eq!(rates("claude-opus-5-6[1m]", 900_000), (4.0, 0.2, 20.0));
        assert_eq!(rates("gemini-4-neon", 900_000), (3.0, 0.15, 15.0));
    }

    /// Token counts and cost that Claude Code reported for a real turn.
    #[test]
    fn matches_claude_codes_own_cost() {
        // It was several requests, each under Haiku's 100k tier; price them as such.
        let p = model_pricing("claude-haiku-5-5", 27_000).unwrap();
        let cost = (1_272.0 * p.input_per_m
            + 88_000.0 * p.cached_per_m
            + 14_870.0 * p.cache_write_per_m
            + 712.0 * p.output_per_m)
            / 1e6;
        assert!((cost - 0.004_337_2).abs() < 1e-9, "got {cost}");
    }

    #[test]
    fn every_prefix_is_reachable() {
        for (i, p) in PRICES.iter().enumerate() {
            assert_eq!(PRICES.iter().position(|q| p.0.starts_with(q.0)), Some(i), "{}", p.0);
        }
    }
}
