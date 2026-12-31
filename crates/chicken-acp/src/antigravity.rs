//! Antigravity (`agy acp`) discovery, login, Gemini-only catalog probing, quota usage,
//! and protocol normalizations learned from T3 Code's Antigravity ACP integration.
use crate::protocol::{
    ConfigOption, ElicitationCreateParams, ElicitationResponse, PermissionOption,
    PermissionOutcome, RequestPermissionParams, RequestPermissionResponse, ToolCallContent,
    ToolCallLocation,
};
use crate::transport::{AcpClient, AcpRpcError, AcpSpawnConfig};
use anyhow::{Context, Result, bail};
use chrono::DateTime;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// `agy acp` 1.5.1 opened model access to all ACP clients (older builds allowlisted editors).
pub const MIN_OPEN_ACCESS_VERSION: (u64, u64, u64) = (1, 5, 1);

/// Resolved Antigravity CLI executable on this machine.
#[derive(Debug, Clone)]
pub struct AntigravityBinary {
    pub path: PathBuf,
    pub version: Option<String>,
}

/// One model discovered from a live ACP session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredModel {
    pub slug: String,
    pub display_name: String,
    #[serde(default)]
    pub description: String,
    /// ACP config option ID for thinking level (e.g. `"thought_level"`), if supported.
    #[serde(default)]
    pub thought_config_id: Option<String>,
    /// Supported thinking level values reported by `agy acp` (e.g. `["low", "medium", "high", "xhigh"]`).
    #[serde(default)]
    pub thought_levels: Vec<String>,
    #[serde(default)]
    pub default_thought_level: Option<String>,
    #[serde(default)]
    pub supports_image: bool,
    #[serde(default)]
    pub supports_audio: bool,
    /// Offers a faster, dearer tier.
    #[serde(default)]
    pub fast: bool,
    /// Approximate context window in tokens (refined live by ACP `usage_update.size`).
    #[serde(default = "default_gemini_window")]
    pub context_window: u64,
}

fn default_gemini_window() -> u64 {
    1_000_000
}

pub fn parse_version(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix("agy_acp_server_")
        .or_else(|| trimmed.strip_prefix('v'))
        .unwrap_or(trimmed);
    let core = stripped.split(['-', '+', ' ']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch))
}

pub fn version_supports_open_access(version: Option<&str>) -> bool {
    match version.and_then(parse_version) {
        Some(v) => v >= MIN_OPEN_ACCESS_VERSION,
        // Unknown version string: let handshake decide instead of rejecting prematurely.
        None => true,
    }
}

/// Locate the `agy` (or `antigravity`) CLI on this machine and check its version.
pub async fn find_antigravity_binary() -> Result<AntigravityBinary> {
    let mut candidates = Vec::new();
    if let Ok(override_path) = std::env::var("CHICKEN_AGY_PATH") {
        let p = override_path.trim();
        if !p.is_empty() {
            candidates.push(PathBuf::from(p));
        }
    }
    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            candidates.push(dir.join("agy"));
            candidates.push(dir.join("antigravity"));
        }
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".local/bin/agy"));
        candidates.push(home.join(".local/bin/antigravity"));
    }

    let mut seen = HashSet::new();
    for path in candidates {
        if !seen.insert(path.clone()) || !path.is_file() {
            continue;
        }
        let version = probe_version(&path).await;
        return Ok(AntigravityBinary { path, version });
    }
    bail!(
        "Antigravity CLI (`agy`) not found on PATH. Install `agy` (>= 1.5.1) or set CHICKEN_AGY_PATH."
    )
}

async fn probe_version(path: &Path) -> Option<String> {
    let out = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new(path)
            .arg("--version")
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .output(),
    )
    .await
    .ok()?
    .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    parse_version(&text).map(|(a, b, c)| format!("{a}.{b}.{c}"))
}

/// Build the spawn configuration for `agy acp`, reusing the user's existing `agy` login.
pub fn build_spawn_config(binary: &AntigravityBinary, cwd: &Path, may_use_tools: bool) -> AcpSpawnConfig {
    let mut args = vec!["acp".to_owned()];
    if may_use_tools {
        args.push("--dangerously-skip-permissions".to_owned());
    }
    let mut env = HashMap::new();
    env.insert("AGY_CLI_DISABLE_AUTO_UPDATE".to_owned(), "true".to_owned());
    env.insert("PYTHONUNBUFFERED".to_owned(), "1".to_owned());
    AcpSpawnConfig {
        program: binary.path.clone(),
        args,
        cwd: cwd.to_path_buf(),
        env,
        // Never leak parent Electron/Crashpad pipes into agy.
        remove_env: vec!["CHROME_CRASHPAD_PIPE_NAME".to_owned()],
    }
}

/// Run interactive `agy acp --login` directly attached to the user's terminal (works locally and over SSH).
pub async fn run_antigravity_login() -> Result<()> {
    let binary = find_antigravity_binary().await?;
    let status = Command::new(&binary.path)
        .args(["acp", "--login"])
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .await
        .with_context(|| format!("failed to run `{} acp --login`", binary.path.display()))?;
    if !status.success() {
        bail!("`agy acp --login` exited with status {status}");
    }
    Ok(())
}

/// Returns true for Gemini models exposed by Antigravity, excluding 3P models and Orchestrator presets.
pub fn is_gemini_model(slug: &str, display_name: &str) -> bool {
    let s = slug.trim().to_ascii_lowercase();
    let n = display_name.trim().to_ascii_lowercase();
    if s.contains("orchestrator") || n.contains("orchestrator") {
        return false;
    }
    s.starts_with("gemini") || n.starts_with("gemini")
}

/// True when an ACP error indicates Google sign-in is required.
pub fn is_sign_in_required(err: &anyhow::Error) -> bool {
    if let Some(rpc) = err.downcast_ref::<AcpRpcError>() {
        return rpc.code == -32000
            || (rpc.code == -32603 && rpc.message.starts_with("No browser is available here"));
    }
    let msg = err.to_string();
    msg.contains("Authentication required") || msg.contains("please sign in")
}

/// Extract the `thought_level` select config option from ACP `configOptions`.
pub fn find_thinking_config(options: &[ConfigOption]) -> Option<&ConfigOption> {
    options
        .iter()
        .find(|o| o.category.as_deref() == Some("thought_level") && o.option_type == "select")
}

/// Extract the `model` select config option from ACP `configOptions`.
pub fn find_model_config(options: &[ConfigOption]) -> Option<&ConfigOption> {
    options.iter().find(|o| {
        (o.id == "model" || o.category.as_deref() == Some("model")) && o.option_type == "select"
    })
}

/// Discover all Gemini models available to the signed-in Antigravity account by probing a
/// short-lived `agy acp` session.
pub async fn discover_gemini_models(cwd: &Path) -> Result<Vec<DiscoveredModel>> {
    let binary = find_antigravity_binary().await?;
    if !version_supports_open_access(binary.version.as_deref()) {
        bail!(
            "Antigravity CLI {} is too old; update to >= 1.5.1 for open ACP model access.",
            binary.version.as_deref().unwrap_or("unknown")
        );
    }
    let cfg = build_spawn_config(&binary, cwd, true);
    let (client, _incoming) = AcpClient::spawn(&cfg)?;

    let res = tokio::time::timeout(Duration::from_secs(45), async {
        let init = client.initialize(env!("CARGO_PKG_VERSION")).await?;
        let auth_method = init
            .auth_methods
            .iter()
            .find(|m| m.id == "oauth-personal")
            .or_else(|| init.auth_methods.first())
            .map(|m| m.id.as_str())
            .unwrap_or("oauth-personal");
        client.authenticate(auth_method).await?;

        let setup = client
            .session_new(&cwd.display().to_string(), &[], None)
            .await?;
        let supports_image = init.agent_capabilities.prompt_capabilities.image;
        let supports_audio = init.agent_capabilities.prompt_capabilities.audio;

        let mut models = Vec::new();
        let mut seen = HashSet::new();
        let raw_entries: Vec<(String, String, String)> =
            if let Some(mc) = find_model_config(&setup.config_options) {
                mc.flat_options()
                    .into_iter()
                    .map(|o| {
                        let name = if o.name.trim().is_empty() {
                            o.value.clone()
                        } else {
                            o.name.clone()
                        };
                        (
                            o.value.clone(),
                            name,
                            o.description.clone().unwrap_or_default(),
                        )
                    })
                    .collect()
            } else if let Some(fb) = &setup.models {
                fb.available_models
                    .iter()
                    .map(|m| {
                        let name = if m.name.trim().is_empty() {
                            m.model_id.clone()
                        } else {
                            m.name.clone()
                        };
                        (
                            m.model_id.clone(),
                            name,
                            m.description.clone().unwrap_or_default(),
                        )
                    })
                    .collect()
            } else {
                Vec::new()
            };

        let current_model = find_model_config(&setup.config_options)
            .and_then(|c| c.current_str())
            .or_else(|| setup.models.as_ref().and_then(|m| m.current_model_id.as_deref()))
            .map(str::to_owned);
        let initial_thinking = find_thinking_config(&setup.config_options).cloned();

        for (slug, display_name, description) in raw_entries {
            if slug.trim().is_empty()
                || !seen.insert(slug.clone())
                || !is_gemini_model(&slug, &display_name)
            {
                continue;
            }
            // Query each Gemini model's exact thinking levels via `session/set_config_option`.
            let thinking_opt = if current_model.as_deref() == Some(slug.as_str()) {
                initial_thinking.clone()
            } else {
                match client
                    .session_set_config_option(&setup.session_id, "model", &slug)
                    .await
                {
                    Ok(updated) => find_thinking_config(&updated).cloned(),
                    Err(_) => initial_thinking.clone(),
                }
            };

            let (thought_config_id, thought_levels, default_thought_level) = match thinking_opt {
                Some(tc) => {
                    let levels = tc
                        .flat_options()
                        .into_iter()
                        .map(|o| o.value.clone())
                        .collect();
                    let default = tc.current_str().map(str::to_owned);
                    (Some(tc.id), levels, default)
                }
                None => (None, Vec::new(), None),
            };

            models.push(DiscoveredModel {
                slug,
                display_name,
                description,
                thought_config_id,
                thought_levels,
                default_thought_level,
                supports_image,
                supports_audio,
                fast: false,
                context_window: default_gemini_window(),
            });
        }
        Ok::<_, anyhow::Error>(models)
    })
    .await;

    client.shutdown().await;
    match res {
        Ok(inner) => inner,
        Err(_) => bail!("timed out probing Antigravity models"),
    }
}

/// Quota window returned by `agy usage --json`.
#[derive(Debug, Clone, PartialEq)]
pub struct AntigravityQuotaBucket {
    pub id: String,
    pub label: String,
    pub window_seconds: i64,
    pub used_percent: f64,
    pub reset_at: i64,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct AntigravityUsageLimits {
    pub buckets: Vec<AntigravityQuotaBucket>,
    pub notice: Option<String>,
}

/// Fetch Antigravity subscription rate-limit windows via `agy usage --json`.
pub async fn fetch_antigravity_usage() -> Result<AntigravityUsageLimits> {
    let binary = find_antigravity_binary().await?;
    let out = tokio::time::timeout(
        Duration::from_secs(30),
        Command::new(&binary.path)
            .args(["usage", "--json"])
            .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output(),
    )
    .await
    .context("`agy usage --json` timed out")?
    .context("failed to run `agy usage --json`")?;

    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    if !out.status.success() {
        let lower = stderr.to_ascii_lowercase();
        if lower.contains("please sign in") || lower.contains("not signed in") {
            bail!("not signed in to Antigravity — run `chicken login --antigravity`");
        }
        if lower.contains("unexpected argument \"usage\"") {
            bail!("update `agy` to >= 1.5.22 to view Antigravity usage limits");
        }
        let msg = stderr.trim();
        bail!(
            "Antigravity usage failed{}",
            if msg.is_empty() {
                String::new()
            } else {
                format!(": {msg}")
            }
        );
    }
    parse_antigravity_usage_json(&stdout)
}

pub fn parse_antigravity_usage_json(raw: &str) -> Result<AntigravityUsageLimits> {
    let val: Value = serde_json::from_str(raw.trim()).context("invalid `agy usage --json`")?;
    if val.get("status").and_then(Value::as_str) != Some("SUCCESS") {
        bail!("Antigravity did not return usable quota information");
    }
    let groups = val
        .pointer("/command/data/groups")
        .and_then(Value::as_array)
        .context("missing usage groups")?;

    let mut buckets = Vec::new();
    for group in groups {
        let group_name = group
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let is_gemini_group = group_name.to_ascii_lowercase().starts_with("gemini");
        let Some(raw_buckets) = group.get("buckets").and_then(Value::as_array) else {
            continue;
        };
        for b in raw_buckets {
            let id = b.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
            // Keep Gemini buckets (matching the user's Gemini-only preference) or unlabeled ones.
            if !is_gemini_group && !id.starts_with("gemini-") && !group_name.is_empty() {
                continue;
            }
            let Some(remaining) = b.get("remaining_fraction").and_then(Value::as_f64) else {
                continue;
            };
            if !remaining.is_finite() {
                continue;
            }
            let window_str = b.get("window").and_then(Value::as_str).unwrap_or("");
            let (label, window_seconds) = match window_str {
                "5h" => ("5h limit".to_owned(), 5 * 3_600),
                "weekly" => ("Weekly".to_owned(), 7 * 86_400),
                _ => (
                    b.get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("Quota")
                        .trim()
                        .to_owned(),
                    0,
                ),
            };
            let reset_at = b
                .get("reset_time")
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp())
                .filter(|&ts| ts > 0)
                .unwrap_or(0);
            buckets.push(AntigravityQuotaBucket {
                id,
                label,
                window_seconds,
                used_percent: ((1.0 - remaining) * 100.0).clamp(0.0, 100.0),
                reset_at,
            });
        }
    }

    let notice = if buckets.is_empty() {
        groups
            .iter()
            .filter_map(|g| g.get("description").and_then(Value::as_str))
            .find(|d| !d.trim().is_empty())
            .map(str::to_owned)
    } else {
        None
    };

    Ok(AntigravityUsageLimits { buckets, notice })
}

// ---------------------------------------------------------------------------
// Antigravity protocol normalizations (ported from T3 Code's AntigravityProtocol.ts)
// ---------------------------------------------------------------------------

/// `agy acp` forwards concurrent child subagent tool calls onto the root stream as
/// `<childConversationUuid>:<toolCallId>`. Ignore those on the parent timeline.
pub fn is_forwarded_child_tool_call(tool_call_id: &str, root_session_id: &str) -> bool {
    let Some((prefix, suffix)) = tool_call_id.split_once(':') else {
        return false;
    };
    if suffix.trim().is_empty() {
        return false;
    }
    if prefix.eq_ignore_ascii_case(root_session_id.trim()) {
        return false;
    }
    uuid::Uuid::parse_str(prefix).is_ok()
}

/// True for `agy`'s internal `update_steps` checklist tool call.
pub fn is_update_steps_call(title: Option<&str>, kind: Option<&str>) -> bool {
    matches!(title.map(str::trim), Some("Run update_steps" | "Running update_steps"))
        && matches!(kind, None | Some("other"))
}

/// Accumulated state for one ACP tool call across incremental `tool_call` / `tool_call_update` frames.
#[derive(Debug, Clone, Default)]
pub struct ToolCallSnapshot {
    /// The agent's own name for the tool, when it gives one (Claude does).
    pub tool_name: String,
    pub tool_call_id: String,
    pub title: String,
    pub kind: String,
    pub status: String,
    pub raw_input: Value,
    pub raw_output: Value,
    pub locations: Vec<ToolCallLocation>,
    pub content: Vec<ToolCallContent>,
}

impl ToolCallSnapshot {
    #[allow(clippy::too_many_arguments)]
    pub fn apply(
        &mut self,
        title: Option<String>,
        kind: Option<String>,
        status: Option<String>,
        raw_input: Option<Value>,
        raw_output: Option<Value>,
        content: Option<Vec<ToolCallContent>>,
        locations: Option<Vec<ToolCallLocation>>,
    ) {
        if let Some(t) = title.filter(|t| !t.trim().is_empty()) {
            self.title = t;
        }
        if let Some(k) = kind.filter(|k| !k.trim().is_empty()) {
            self.kind = k;
        }
        if let Some(s) = status.filter(|s| !s.trim().is_empty()) {
            self.status = s;
        }
        if let Some(ri) = raw_input.filter(|v| !v.is_null()) {
            self.raw_input = ri;
        }
        if let Some(ro) = raw_output.filter(|v| !v.is_null()) {
            self.raw_output = ro;
        }
        if let Some(c) = content {
            self.content = c;
        }
        if let Some(l) = locations {
            self.locations = l;
        }
    }

    pub fn command_line(&self) -> Option<String> {
        for key in ["CommandLine", "command_line", "commandLine", "command"] {
            if let Some(s) = self.raw_input.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return Some(s.trim().to_owned());
            }
        }
        for key in ["commandLine", "command_line", "command"] {
            if let Some(s) = self.raw_output.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return Some(s.trim().to_owned());
            }
        }
        None
    }

    pub fn exit_code(&self) -> Option<i64> {
        self.raw_output
            .get("exitCode")
            .or_else(|| self.raw_output.get("exit_code"))
            .and_then(Value::as_i64)
            .or_else(|| split_exit_code(self.raw_output.as_str()?).map(|(code, _)| code))
    }

    pub fn combined_output(&self) -> Option<String> {
        for key in ["combinedOutput", "combined_output", "output", "text"] {
            if let Some(s) = self.raw_output.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return Some(s.to_owned());
            }
        }
        if let Some(s) = self.raw_output.as_str()
            && !s.trim().is_empty()
        {
            return Some(split_exit_code(s).map_or(s, |(_, output)| output).to_owned());
        }
        if let Some(parts) = self.raw_output.as_array() {
            let texts: Vec<&str> = parts.iter().filter_map(|p| p["text"].as_str()).collect();
            if !texts.is_empty() {
                return Some(texts.join("\n"));
            }
        }
        for c in &self.content {
            if let ToolCallContent::Content { content } = c
                && let Some(t) = content.get("text").and_then(Value::as_str)
                && !t.trim().is_empty()
            {
                return Some(t.to_owned());
            }
        }
        None
    }

    pub fn target_path(&self) -> Option<String> {
        if let Some(loc) = self.locations.first()
            && !loc.path.trim().is_empty()
        {
            return Some(loc.path.clone());
        }
        for c in &self.content {
            if let ToolCallContent::Diff { path, .. } = c
                && !path.trim().is_empty()
            {
                return Some(path.clone());
            }
        }
        for key in [
            "TargetFile",
            "target_file",
            "AbsolutePath",
            "absolute_path",
            "Path",
            "path",
            "File",
            "DirectoryPath",
            "SearchPath",
            "file_path",
            "notebook_path",
        ] {
            if let Some(s) = self.raw_input.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return Some(s.trim().to_owned());
            }
        }
        None
    }

    pub fn search_query(&self) -> Option<String> {
        for key in ["Query", "query", "Pattern", "pattern", "search_term"] {
            if let Some(s) = self.raw_input.get(key).and_then(Value::as_str)
                && !s.trim().is_empty()
            {
                return Some(s.trim().to_owned());
            }
        }
        None
    }

    /// `agy` reports `run_command` as `completed` even when the shell exits non-zero.
    pub fn is_ok(&self) -> bool {
        if self.status == "failed" {
            return false;
        }
        if self.kind == "execute"
            && let Some(code) = self.exit_code()
            && code != 0
        {
            return false;
        }
        true
    }
}

/// Claude's shell reports a failure as `Exit code 3`, then the output.
fn split_exit_code(output: &str) -> Option<(i64, &str)> {
    let rest = output.strip_prefix("Exit code ")?;
    let (code, output) = rest.split_once('\n').unwrap_or((rest, ""));
    Some((code.trim().parse().ok()?, output))
}

/// Compute `(added_lines, removed_lines)` and edited file paths from ACP `ToolCallContent::Diff` entries.
pub fn extract_diffstat(content: &[ToolCallContent]) -> (Vec<String>, Option<(usize, usize)>) {
    let mut paths = Vec::new();
    let mut added = 0usize;
    let mut removed = 0usize;
    let mut saw_diff = false;
    for entry in content {
        if let ToolCallContent::Diff {
            path,
            old_text,
            new_text,
        } = entry
        {
            saw_diff = true;
            if !path.is_empty() && !paths.contains(path) {
                paths.push(path.clone());
            }
            let old_lines: Vec<&str> = old_text
                .as_deref()
                .map(|s| s.lines().collect())
                .unwrap_or_default();
            let new_lines: Vec<&str> = new_text
                .as_deref()
                .map(|s| s.lines().collect())
                .unwrap_or_default();
            // Simple line-level diff count via common prefix/suffix trim.
            let mut prefix = 0;
            while prefix < old_lines.len()
                && prefix < new_lines.len()
                && old_lines[prefix] == new_lines[prefix]
            {
                prefix += 1;
            }
            let mut suffix = 0;
            while suffix + prefix < old_lines.len()
                && suffix + prefix < new_lines.len()
                && old_lines[old_lines.len() - 1 - suffix]
                    == new_lines[new_lines.len() - 1 - suffix]
            {
                suffix += 1;
            }
            removed += old_lines.len().saturating_sub(prefix + suffix);
            added += new_lines.len().saturating_sub(prefix + suffix);
        }
    }
    (paths, saw_diff.then_some((added, removed)))
}

/// Parsed user-input question form from `agy`'s `elicitation/create` or `interaction_*` permission RPC.
#[derive(Debug, Clone)]
pub struct ParsedQuestion {
    pub id: String,
    /// The form field for an answer in the user's own words.
    pub other_id: String,
    pub header: Option<String>,
    pub question: String,
    pub multi_select: bool,
    pub options: Vec<(String, Option<String>, String)>, // (label, description, wire_const)
}

#[derive(Debug, Clone)]
pub struct ParsedElicitation {
    pub questions: Vec<ParsedQuestion>,
}

impl ParsedElicitation {
    /// Encode user answers `(selected_labels, other_text)` per question back into an ACP `ElicitationResponse`.
    pub fn build_response(
        &self,
        answers: &[(Vec<String>, Option<String>)],
        cancelled: bool,
    ) -> ElicitationResponse {
        if cancelled {
            return ElicitationResponse {
                action: "cancel".to_owned(),
                content: None,
            };
        }
        let mut content = Map::new();
        for (q, (selected, other)) in self.questions.iter().zip(answers.iter()) {
            let other_id = q.other_id.clone();
            if q.multi_select {
                let mut mapped = Vec::new();
                for label in selected {
                    if let Some((_, _, wire)) = q.options.iter().find(|(l, _, _)| l == label) {
                        mapped.push(Value::String(wire.clone()));
                    }
                }
                content.insert(q.id.clone(), Value::Array(mapped));
                if let Some(text) = other.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    content.insert(other_id, Value::String(text.to_owned()));
                }
            } else if let Some(label) = selected.first() {
                if let Some((_, _, wire)) = q.options.iter().find(|(l, _, _)| l == label) {
                    content.insert(q.id.clone(), Value::String(wire.clone()));
                } else {
                    content.insert(other_id, Value::String(label.clone()));
                }
            } else if let Some(text) = other.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                content.insert(other_id, Value::String(text.to_owned()));
            }
        }
        ElicitationResponse {
            action: "accept".to_owned(),
            content: Some(Value::Object(content)),
        }
    }
}

/// Parse `agy`'s `ask_question` `elicitation/create` form schema (`q1`, `q1_other`, `q2`, ...).
pub fn extract_elicitation_form(params: &ElicitationCreateParams) -> Option<ParsedElicitation> {
    if params.mode.as_deref() != Some("form") {
        return None;
    }
    let props = params.requested_schema.get("properties")?.as_object()?;
    let mut keys: Vec<&String> = props
        .keys()
        .filter(|k| !k.ends_with("_other") && !k.ends_with("_custom"))
        .collect();
    // Sort `q1, q2, ..., q10` numerically rather than lexically.
    keys.sort_by_key(|k| {
        k.strip_prefix('q')
            .and_then(|n| n.parse::<u32>().ok())
            .map(|n| (0u8, n, String::new()))
            .unwrap_or_else(|| (1u8, 0, (*k).clone()))
    });

    // Claude puts a lone question in the message, not in its field.
    let lone = (keys.len() == 1 && keys[0].starts_with("question_"))
        .then(|| params.message.as_deref().map(str::trim))
        .flatten()
        .filter(|m| !m.is_empty());

    let mut questions = Vec::new();
    for (idx, key) in keys.into_iter().enumerate() {
        let field = props.get(key)?;
        let ty = field.get("type").and_then(Value::as_str).unwrap_or("");
        let (multi_select, entries) = if ty == "string" {
            (false, field.get("oneOf").and_then(Value::as_array)?)
        } else if ty == "array" {
            (
                true,
                field
                    .get("items")
                    .and_then(|i| i.get("anyOf"))
                    .and_then(Value::as_array)?,
            )
        } else {
            continue;
        };
        let mut options = Vec::new();
        for entry in entries {
            let Some(wire) = entry.get("const").and_then(Value::as_str) else {
                continue;
            };
            let label = entry
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(wire)
                .to_owned();
            let desc = entry
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != label)
                .map(str::to_owned);
            options.push((label, desc, wire.to_owned()));
        }
        if options.is_empty() {
            continue;
        }
        let title = field
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let desc = field
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(lone);
        let (header, question) = match (title, desc) {
            (Some(t), Some(d)) => (Some(t.to_owned()), d.to_owned()),
            (Some(t), None) => (Some(format!("Question {}", idx + 1)), t.to_owned()),
            (None, Some(d)) => (Some(format!("Question {}", idx + 1)), d.to_owned()),
            (None, None) => (Some(format!("Question {}", idx + 1)), "Choose an option.".to_owned()),
        };
        let custom = format!("{key}_custom");
        questions.push(ParsedQuestion {
            other_id: if props.contains_key(&custom) { custom } else { format!("{key}_other") },
            id: key.clone(),
            header,
            question,
            multi_select,
            options,
        });
    }
    (!questions.is_empty()).then_some(ParsedElicitation { questions })
}

/// Parse `agy`'s `interaction_*` `session/request_permission` prompt as a single-choice question.
pub fn extract_permission_question(params: &RequestPermissionParams) -> Option<ParsedQuestion> {
    if !params.tool_call.tool_call_id.starts_with("interaction_") || params.options.is_empty() {
        return None;
    }
    let options: Vec<(String, Option<String>, String)> = params
        .options
        .iter()
        .filter(|o| !o.option_id.trim().is_empty())
        .map(|o| {
            let label = if o.name.trim().is_empty() {
                o.option_id.clone()
            } else {
                o.name.trim().to_owned()
            };
            (label, None, o.option_id.clone())
        })
        .collect();
    if options.is_empty() {
        return None;
    }
    let question = params
        .tool_call
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Choose an option.")
        .to_owned();
    Some(ParsedQuestion {
        other_id: String::new(),
        id: params.tool_call.tool_call_id.clone(),
        header: Some("Question".to_owned()),
        question,
        multi_select: false,
        options,
    })
}

/// Pick the best auto-allow option for a non-question `session/request_permission` request.
pub fn allow_permission_response(options: &[PermissionOption]) -> RequestPermissionResponse {
    let pick = options
        .iter()
        .find(|o| o.kind == "allow_once" && !o.option_id.trim().is_empty())
        .or_else(|| {
            options
                .iter()
                .find(|o| o.kind == "allow_always" && !o.option_id.trim().is_empty())
        })
        .or_else(|| options.iter().find(|o| !o.option_id.trim().is_empty()));
    match pick {
        Some(opt) => RequestPermissionResponse {
            outcome: PermissionOutcome::Selected {
                option_id: opt.option_id.clone(),
            },
        },
        None => RequestPermissionResponse {
            outcome: PermissionOutcome::Cancelled,
        },
    }
}

/// Build `_meta` for `session/new` / `session/resume` when appending concise system instructions.
pub fn session_meta(supports_system_prompt_append: bool, append: Option<&str>) -> Option<Value> {
    let text = append.map(str::trim).filter(|s| !s.is_empty())?;
    supports_system_prompt_append.then(|| {
        json!({
            "antigravity": {
                "systemPrompt": {
                    "append": text
                }
            }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_versions_and_enforces_open_access_floor() {
        assert_eq!(parse_version("1.6.6"), Some((1, 6, 6)));
        assert_eq!(parse_version("agy_acp_server_1.5.1"), Some((1, 5, 1)));
        assert_eq!(parse_version("v1.5.0-rc1"), Some((1, 5, 0)));
        assert!(!version_supports_open_access(Some("1.5.0")));
        assert!(version_supports_open_access(Some("1.5.1")));
        assert!(version_supports_open_access(Some("1.6.6")));
        assert!(version_supports_open_access(None));
    }

    #[test]
    fn filters_strictly_to_gemini_models() {
        assert!(is_gemini_model("gemini-4-neon", "Gemini 4 Neon"));
        assert!(is_gemini_model("gemini-3.8-flash", "Gemini 3.8 Flash"));
        assert!(is_gemini_model("model-x", "Gemini Pro"));
        assert!(!is_gemini_model("gemini-pro-orchestrator-neon", "Orchestrator (Neon)"));
        assert!(!is_gemini_model("gemini-pro-orchestrator", "Orchestrator (Carbon)"));
        assert!(!is_gemini_model("claude-sonnet-4-6", "Claude Sonnet 4.6"));
        assert!(!is_gemini_model("gpt-5.4", "GPT-5.4"));
    }

    #[test]
    fn detects_forwarded_child_tool_calls() {
        let root = "11111111-1111-4111-8111-111111111111";
        let child = "22222222-2222-4222-8222-222222222222";
        assert!(is_forwarded_child_tool_call(&format!("{child}:call_1"), root));
        assert!(!is_forwarded_child_tool_call(&format!("{root}:call_1"), root));
        assert!(!is_forwarded_child_tool_call("call_1", root));
    }

    #[test]
    fn parses_agy_usage_json_for_gemini_buckets() {
        let raw = r#"{
            "status": "SUCCESS",
            "command": {
                "name": "usage",
                "data": {
                    "groups": [
                        {
                            "name": "Gemini models",
                            "buckets": [
                                {"id": "gemini-5h", "window": "5h", "remaining_fraction": 0.75, "reset_time": "2026-12-30T23:00:00Z"},
                                {"id": "gemini-weekly", "window": "weekly", "remaining_fraction": 0.60, "reset_time": "2027-01-05T00:00:00Z"}
                            ]
                        },
                        {
                            "name": "Claude and GPT models",
                            "buckets": [
                                {"id": "3p-5h", "window": "5h", "remaining_fraction": 0.20, "reset_time": "2026-12-30T23:00:00Z"}
                            ]
                        }
                    ]
                }
            }
        }"#;
        let parsed = parse_antigravity_usage_json(raw).unwrap();
        assert_eq!(parsed.buckets.len(), 2);
        assert_eq!(parsed.buckets[0].label, "5h limit");
        assert!((parsed.buckets[0].used_percent - 25.0).abs() < 1e-6);
        assert_eq!(parsed.buckets[1].label, "Weekly");
        assert!((parsed.buckets[1].used_percent - 40.0).abs() < 1e-6);
    }

    #[test]
    fn parses_ask_question_elicitation_and_encodes_response() {
        let params = ElicitationCreateParams {
            session_id: Some("s1".into()),
            mode: Some("form".into()),
            message: Some("1 question".into()),
            requested_schema: json!({
                "type": "object",
                "properties": {
                    "q10": {
                        "type": "string",
                        "title": "Second?",
                        "oneOf": [{"const": "1", "title": "Yes"}, {"const": "2", "title": "No"}]
                    },
                    "q10_other": {"type": "string", "title": "Other"},
                    "q2": {
                        "type": "array",
                        "title": "First?",
                        "items": {"anyOf": [{"const": "1", "title": "A"}, {"const": "2", "title": "B"}]}
                    },
                    "q2_other": {"type": "string", "title": "Other"}
                }
            }),
        };
        let form = extract_elicitation_form(&params).unwrap();
        assert_eq!(form.questions.len(), 2);
        assert_eq!(form.questions[0].id, "q2");
        assert!(form.questions[0].multi_select);
        assert_eq!(form.questions[1].id, "q10");
        assert!(!form.questions[1].multi_select);

        let resp = form.build_response(
            &[
                (vec!["A".into(), "B".into()], Some("custom".into())),
                (vec!["No".into()], None),
            ],
            false,
        );
        assert_eq!(resp.action, "accept");
        let content = resp.content.unwrap();
        assert_eq!(content["q2"], json!(["1", "2"]));
        assert_eq!(content["q2_other"], json!("custom"));
        assert_eq!(content["q10"], json!("2"));
    }

    #[test]
    fn computes_diffstat_from_diff_blocks() {
        let content = vec![ToolCallContent::Diff {
            path: "src/lib.rs".into(),
            old_text: Some("a\nb\nc\n".into()),
            new_text: Some("a\nx\ny\nc\n".into()),
        }];
        let (paths, stat) = extract_diffstat(&content);
        assert_eq!(paths, vec!["src/lib.rs"]);
        assert_eq!(stat, Some((2, 1)));
    }

    #[test]
    fn reads_claude_question_forms() {
        let params: ElicitationCreateParams = serde_json::from_value(json!({
            "mode": "form", "message": "Which color?",
            "requestedSchema": {"properties": {
                "question_0": {"type": "string", "title": "Color", "oneOf": [{"const": "Red"}, {"const": "Blue"}]},
                "question_0_custom": {"type": "string", "title": "Other"}}}
        }))
        .unwrap();
        let form = extract_elicitation_form(&params).unwrap();
        assert_eq!(form.questions.len(), 1);
        assert_eq!(form.questions[0].question, "Which color?");
        assert_eq!(form.questions[0].header.as_deref(), Some("Color"));
        let typed = form.build_response(&[(vec![], Some("Green".into()))], false);
        assert_eq!(typed.content.unwrap(), json!({"question_0_custom": "Green"}));
    }

    #[test]
    fn reads_claude_shell_failures() {
        let call = ToolCallSnapshot {
            kind: "execute".into(),
            raw_output: json!("Exit code 3\none\nthree"),
            ..Default::default()
        };
        assert_eq!(call.exit_code(), Some(3));
        assert_eq!(call.combined_output().as_deref(), Some("one\nthree"));
        assert!(!call.is_ok());
    }
}
