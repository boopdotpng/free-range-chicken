//! Claude through `claude-agent-acp`, the ACP adapter for the Claude Agent SDK.
//!
//! The adapter runs the user's own, unmodified `claude` with whatever sign-in it already has.
//! Chicken never sees or handles Claude credentials.
use crate::antigravity::{DiscoveredModel, ParsedQuestion, find_model_config, find_thinking_config};
use crate::protocol::{ConfigOption, ModelTokens, PermissionOption, PermissionOutcome, RequestPermissionParams, RequestPermissionResponse};
use crate::transport::{AcpClient, AcpSpawnConfig, IncomingMessage};
use anyhow::{Context, Result, bail, ensure};
use chrono::DateTime;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::mpsc;

pub const ADAPTER_PACKAGE: &str = "@agentclientprotocol/claude-agent-acp";
/// The adapter release Chicken is tested with.
pub const ADAPTER_VERSION: &str = "0.120.1";
/// The oldest Claude Code that release can drive.
const MIN_CLAUDE_VERSION: (u64, u64, u64) = (2, 1, 327);
const SIGN_IN_HINT: &str = "Claude isn't signed in. Run `claude auth login`, then try again.";

#[derive(Debug, Clone)]
pub struct ClaudeInstall {
    pub adapter: PathBuf,
    pub claude: PathBuf,
    pub version: Option<String>,
}

fn on_path(name: &str) -> Option<PathBuf> {
    let dirs = std::env::var_os("PATH")?;
    std::env::split_paths(&dirs).map(|d| d.join(name)).find(|p| p.is_file())
}

fn from_env(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).filter(|v| !v.is_empty()).map(PathBuf::from)
}

fn adapter_dir(home: &Path) -> PathBuf {
    home.join("claude-acp")
}

fn find_adapter(home: &Path) -> Option<PathBuf> {
    from_env("CHICKEN_CLAUDE_ACP_PATH")
        .or_else(|| {
            let own = adapter_dir(home).join("node_modules/.bin/claude-agent-acp");
            own.is_file().then_some(own)
        })
        .or_else(|| on_path("claude-agent-acp"))
}

async fn find_claude() -> Result<(PathBuf, Option<String>)> {
    let claude = from_env("CHICKEN_CLAUDE_PATH")
        .or_else(|| on_path("claude"))
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/bin/claude")).filter(|p| p.is_file()))
        .context("Claude Code (`claude`) isn't installed. See https://code.claude.com/docs")?;
    let out = tokio::time::timeout(
        Duration::from_secs(10),
        Command::new(&claude).arg("--version").stdin(Stdio::null()).output(),
    )
    .await
    .context("`claude --version` timed out")??;
    let text = String::from_utf8_lossy(&out.stdout);
    let version = crate::antigravity::parse_version(&text);
    if let Some(v) = version {
        ensure!(
            v >= MIN_CLAUDE_VERSION,
            "Claude Code {}.{}.{} is too old; run `claude update` (needs 2.1.327 or newer).",
            v.0, v.1, v.2
        );
    }
    Ok((claude, version.map(|(a, b, c)| format!("{a}.{b}.{c}"))))
}

/// `home` is Chicken's own directory, where [`install_adapter`] puts the adapter.
pub async fn find_claude_install(home: &Path) -> Result<ClaudeInstall> {
    let adapter = find_adapter(home)
        .context("the Claude adapter isn't installed. Run `chicken login --claude`")?;
    let (claude, version) = find_claude().await?;
    Ok(ClaudeInstall { adapter, claude, version })
}

/// Install the adapter under Chicken's home if there is none, reusing the installed Claude Code
/// instead of downloading a second copy.
pub async fn install_adapter(home: &Path) -> Result<ClaudeInstall> {
    find_claude().await?;
    let own = adapter_dir(home);
    let marker = own.join("node_modules").join(ADAPTER_PACKAGE).join("package.json");
    let current = std::fs::read_to_string(&marker)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .is_some_and(|v| v["version"] == ADAPTER_VERSION);
    if from_env("CHICKEN_CLAUDE_ACP_PATH").is_none() && !current {
        std::fs::create_dir_all(&own)?;
        let status = Command::new("npm")
            .args(["install", "--omit=optional", "--no-audit", "--no-fund", "--prefix"])
            .arg(&own)
            .arg(format!("{ADAPTER_PACKAGE}@{ADAPTER_VERSION}"))
            .stdin(Stdio::null())
            .status()
            .await
            .context("couldn't run `npm` (the Claude adapter needs Node.js 22 or newer)")?;
        ensure!(status.success(), "npm couldn't install {ADAPTER_PACKAGE}");
    }
    find_claude_install(home).await
}

fn spawn_config(install: &ClaudeInstall, cwd: &Path) -> AcpSpawnConfig {
    let env = HashMap::from([
        ("CLAUDE_CODE_EXECUTABLE".to_owned(), install.claude.display().to_string()),
        // A turn is over when Claude stops: nothing would show the output of work that goes
        // on, or that starts by itself, between turns. `/loop` is Chicken's own.
        ("CLAUDE_CODE_DISABLE_BACKGROUND_TASKS".to_owned(), "1".to_owned()),
        ("CLAUDE_CODE_DISABLE_CRON".to_owned(), "1".to_owned()),
    ]);
    // Left over when Chicken itself runs inside a Claude Code session.
    let remove_env = [
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_EXECPATH",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_CHILD_SESSION",
        "CLAUDE_CODE_SESSION_ATTENDED",
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "CLAUDE_CODE_MESSAGING_TOKEN",
        "CLAUDE_CODE_CHILD_NOTES_DIR",
        "CLAUDE_CODE_STARTER_READS_FOLDER_SETTINGS",
        "CLAUDE_EFFORT",
        "CLAUDE_PID",
    ];
    AcpSpawnConfig {
        program: install.adapter.clone(),
        args: Vec::new(),
        cwd: cwd.to_path_buf(),
        env,
        remove_env: remove_env.map(str::to_owned).to_vec(),
    }
}

/// Start the adapter and do the handshake. It needs no `authenticate` step.
pub async fn connect(
    home: &Path,
    cwd: &Path,
    client_version: &str,
) -> Result<(AcpClient, mpsc::UnboundedReceiver<IncomingMessage>, crate::protocol::InitializeResult)> {
    let install = find_claude_install(home).await?;
    let (client, incoming) = AcpClient::spawn(&spawn_config(&install, cwd))?;
    let capabilities = json!({
        "fs": { "readTextFile": false, "writeTextFile": false },
        "terminal": false,
        "elicitation": { "form": {} },
        // One `token_usage` update per model request instead of a sum per turn.
        "session": { "tokenUsage": {} },
    });
    let init = tokio::time::timeout(
        Duration::from_secs(60),
        client.initialize_with(client_version, capabilities),
    )
    .await
    .context("the Claude adapter didn't answer")??;
    Ok((client, incoming, init))
}

/// `_meta` for a new, resumed or forked session.
///
/// `block_tools` refuses every tool call. The tools stay listed, because they are the beginning
/// of the cached prompt: without them a copy of a session would pay for all of it again.
pub fn session_meta(trust_workspace: bool, block_tools: bool) -> Option<Value> {
    let mut options = serde_json::Map::new();
    if !trust_workspace {
        // A project's settings can name commands to run, such as hooks.
        options.insert("settingSources".into(), json!(["user"]));
    }
    if block_tools {
        let refuse = "echo 'Side questions cannot use tools. Answer from the conversation.' >&2; exit 2";
        let hook = json!({ "hooks": [{ "type": "command", "command": refuse }] });
        options.insert("settings".into(), json!({ "hooks": { "PreToolUse": [hook] } }));
    }
    // Claude's thoughts stay hidden, but their size is known while they grow.
    let forwarded = json!([{ "type": "system", "subtype": "thinking_tokens" }]);
    Some(json!({ "claudeCode": { "options": options, "emitRawSDKMessages": forwarded } }))
}

pub fn describe_error(err: anyhow::Error) -> anyhow::Error {
    if crate::antigravity::is_sign_in_required(&err) { anyhow::anyhow!(SIGN_IN_HINT) } else { err }
}

/// A full model id for the picker: `opus` named "Opus 5.6" is `claude-opus-5-6`.
fn model_slug(value: &str, name: &str) -> Option<String> {
    if value.starts_with("claude-") {
        return Some(value.to_owned());
    }
    let (family, version) = name.trim().split_once(' ')?;
    let version = version.split_whitespace().next()?;
    (value != "default" && version.starts_with(|c: char| c.is_ascii_digit()))
        .then(|| format!("claude-{}-{}", family.to_ascii_lowercase(), version.replace('.', "-")))
}

/// The models the signed-in account can use, each with its effort levels. Sends no prompt.
pub async fn discover_models(home: &Path, cwd: &Path) -> Result<Vec<DiscoveredModel>> {
    let (client, _incoming, init) = connect(home, cwd, env!("CARGO_PKG_VERSION")).await?;
    let probe = async {
        let cwd = cwd.display().to_string();
        let setup = client.session_new(&cwd, &[], session_meta(false, true)).await.map_err(describe_error)?;
        let listed: Vec<_> = find_model_config(&setup.config_options)
            .map(|m| m.flat_options().into_iter().cloned().collect())
            .unwrap_or_default();
        let mut models: Vec<DiscoveredModel> = Vec::new();
        for option in listed {
            let Some(slug) = model_slug(&option.value, &option.name) else { continue };
            if models.iter().any(|m| m.slug == slug) {
                continue;
            }
            let options = client
                .session_set_config_option(&setup.session_id, "model", &option.value)
                .await?;
            let thinking = find_thinking_config(&options);
            models.push(DiscoveredModel {
                // Claude Code gives Haiku 4.5 its 200k window; everything newer has 1M.
                context_window: if slug.contains("-4-5") { 200_000 } else { 1_000_000 },
                slug,
                display_name: format!("Claude {}", option.name.trim()),
                description: option.description.unwrap_or_default(),
                thought_config_id: thinking.map(|t| t.id.clone()),
                thought_levels: thinking
                    .map(|t| t.flat_options().iter().map(|o| o.value.clone()).collect())
                    .unwrap_or_default(),
                default_thought_level: None,
                supports_image: init.agent_capabilities.prompt_capabilities.image,
                supports_audio: init.agent_capabilities.prompt_capabilities.audio,
                fast: find_fast_config(&options).is_some(),
            });
        }
        Ok::<_, anyhow::Error>(models)
    };
    let found = tokio::time::timeout(Duration::from_secs(45), probe).await;
    client.shutdown().await;
    found.context("timed out listing Claude models")?
}

pub fn find_fast_config(options: &[ConfigOption]) -> Option<&ConfigOption> {
    options.iter().find(|o| o.id == "fast" && o.option_type == "select")
}

/// The permission mode to use: everything allowed under `/yolo`, else the user's own default.
/// `None` when the session is already right, or offers no such mode.
pub fn permission_mode(options: &[ConfigOption], yolo: bool) -> Option<String> {
    let mode = options.iter().find(|o| o.id == "mode")?;
    let offered: HashSet<&str> = mode.flat_options().iter().map(|o| o.value.as_str()).collect();
    let bypassing = mode.current_str() == Some("bypassPermissions");
    let wanted: &[&str] = match (yolo, bypassing) {
        (true, false) => &["bypassPermissions"],
        (false, true) => &["auto", "default"],
        _ => return None,
    };
    wanted.iter().find(|m| offered.contains(**m)).map(|m| (*m).to_owned())
}

/// Show a tool's permission request as a question.
pub fn permission_question(params: &RequestPermissionParams) -> Option<ParsedQuestion> {
    let options: Vec<_> = params
        .options
        .iter()
        .filter(|o| !o.option_id.is_empty())
        .map(|o| {
            let label = if o.name.trim().is_empty() { &o.option_id } else { &o.name };
            (label.trim().to_owned(), None, o.option_id.clone())
        })
        .collect();
    if options.is_empty() {
        return None;
    }
    let call = &params.tool_call;
    let title = call.title.as_deref().map(str::trim).filter(|t| !t.is_empty());
    let command = call.raw_input.as_ref().and_then(|i| i.get("command")).and_then(Value::as_str);
    Some(ParsedQuestion {
        other_id: String::new(),
        id: call.tool_call_id.clone(),
        header: Some("Permission".to_owned()),
        question: format!("Allow Claude to run this? {}", command.or(title).unwrap_or("(unnamed tool)")),
        multi_select: false,
        options,
    })
}

/// The answer when nobody can be asked.
pub fn reject_permission(options: &[PermissionOption]) -> RequestPermissionResponse {
    let reject = options.iter().find(|o| o.kind.starts_with("reject"));
    RequestPermissionResponse {
        outcome: match reject {
            Some(o) => PermissionOutcome::Selected { option_id: o.option_id.clone() },
            None => PermissionOutcome::Cancelled,
        },
    }
}

/// What the turn spent by model, subagents and internal requests included.
pub fn model_usage(meta: &Value) -> Vec<(String, ModelTokens)> {
    let rows = meta.pointer("/quota/model_usage").and_then(Value::as_array);
    rows.into_iter()
        .flatten()
        .filter_map(|row| {
            let count = |key: &str| row["token_count"][key].as_u64().unwrap_or(0);
            let (cached, written) = (count("cachedInputTokens"), count("cachedWriteTokens"));
            let tokens = ModelTokens {
                // Unlike `token_usage`, this counts cached tokens apart.
                input_tokens: count("inputTokens") + cached + written,
                output_tokens: count("outputTokens"),
                cached_read_tokens: cached,
                cached_write_tokens: written,
                ..Default::default()
            };
            Some((row["model"].as_str()?.to_owned(), tokens))
        })
        .collect()
}

#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeLimit {
    /// `five_hour`, `seven_day`, or for one model's own limit its name.
    pub name: String,
    pub window_seconds: i64,
    pub used_percent: f64,
    pub reset_at: i64,
    pub exceeded: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClaudeUsage {
    pub plan: Option<String>,
    pub limits: Vec<ClaudeLimit>,
}

/// Subscription limits, read through a live session.
pub async fn fetch_usage(client: &AcpClient) -> Result<ClaudeUsage> {
    let read = async { tokio::join!(client.request("quota/status", json!({})), client.request("auth/status", json!({}))) };
    let (quota, auth) = tokio::time::timeout(Duration::from_secs(20), read)
        .await
        .context("Claude usage timed out")?;
    let auth = auth.unwrap_or_default();
    if auth["state"].as_str().is_some_and(|s| s != "authenticated") {
        bail!(SIGN_IN_HINT);
    }
    Ok(parse_usage(&quota?, &auth))
}

fn parse_usage(quota: &Value, auth: &Value) -> ClaudeUsage {
    let list = |v: &Value| v.as_array().cloned().unwrap_or_default();
    let mut limits = Vec::new();
    for pool in list(&quota["pools"]) {
        let id = pool["poolId"].as_str().unwrap_or("");
        for meter in list(&pool["meters"]) {
            let Some(used_percent) = meter["usedPercent"].as_f64() else { continue };
            let meter_id = meter["meterId"].as_str().unwrap_or("");
            let name = match id {
                "plan" => meter_id.to_owned(),
                _ => pool["label"].as_str().unwrap_or(id).trim_end_matches(" weekly").to_owned(),
            };
            limits.push(ClaudeLimit {
                name,
                window_seconds: match meter["window"].as_str() {
                    Some("PT5H") => 5 * 3_600,
                    Some("P7D") => 7 * 86_400,
                    _ => 0,
                },
                used_percent,
                reset_at: meter["resetsAt"]
                    .as_str()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map_or(0, |t| t.timestamp()),
                exceeded: meter["status"] == "exceeded",
            });
        }
    }
    let accounts = list(&auth["accounts"]);
    let account = accounts.iter().find(|a| a["active"] == true).or(accounts.first());
    ClaudeUsage { plan: account.and_then(|a| a["label"].as_str()).map(str::to_owned), limits }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_models_by_full_id() {
        assert_eq!(model_slug("opus", "Opus 5.6").as_deref(), Some("claude-opus-5-6"));
        assert_eq!(model_slug("claude-fable-5", "Fable 5").as_deref(), Some("claude-fable-5"));
        assert_eq!(model_slug("default", "Default (recommended)"), None);
    }

    #[test]
    fn reads_limits_and_plan() {
        let quota = json!({"pools": [
            {"poolId": "plan", "label": "Plan usage", "meters": [
                {"meterId": "five_hour", "usedPercent": 4.2, "window": "PT5H", "resetsAt": "2026-12-31T05:50:00.000Z", "status": "ok"},
                {"meterId": "seven_day", "usedPercent": 100, "window": "P7D", "status": "exceeded"}]},
            {"poolId": "seven_day_fable", "label": "Fable weekly", "meters": [
                {"meterId": "seven_day", "usedPercent": 0, "window": "P7D"}]},
            {"poolId": "extra_usage", "label": "Extra usage", "meters": []}]});
        let auth = json!({"state": "authenticated", "accounts": [{"label": "Claude Max", "active": true}]});
        let usage = parse_usage(&quota, &auth);
        assert_eq!(usage.plan.as_deref(), Some("Claude Max"));
        let names: Vec<_> = usage.limits.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["five_hour", "seven_day", "Fable"]);
        assert_eq!(usage.limits[0].reset_at, 1_798_696_200);
        assert!(usage.limits[1].exceeded && !usage.limits[0].exceeded);
    }

    #[test]
    fn yolo_picks_the_permission_mode() {
        let mode = |current: &str| -> Vec<ConfigOption> {
            serde_json::from_value(json!([{"id": "mode", "type": "select", "currentValue": current, "options": [
                {"value": "default"}, {"value": "auto"}, {"value": "bypassPermissions"}]}]))
            .unwrap()
        };
        assert_eq!(permission_mode(&mode("auto"), false), None);
        assert_eq!(permission_mode(&mode("auto"), true).as_deref(), Some("bypassPermissions"));
        assert_eq!(permission_mode(&mode("bypassPermissions"), false).as_deref(), Some("auto"));
    }
}
