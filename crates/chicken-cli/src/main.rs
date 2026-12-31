#[cfg(test)]
mod perf;
mod app;
mod audio;
mod bridge;
mod demo;
#[cfg(test)]
#[allow(dead_code)]
mod diff;
mod images;
mod links;
mod math;
mod mascot;
mod mermaid;
mod settings;
mod term;
mod ui;

use anyhow::{Result, ensure};
use chicken_core::auth;
use chicken_core::engine::TurnReport;
use chicken_core::models::{self, ModelInfo, ProviderKind};
use chicken_core::runtime::{AgentRuntime, RuntimeHandle, RuntimeOptions};
use chicken_core::security::{FenceMode, TrustStore, inspect_workspace_trust};
use chicken_core::testing::{ScriptedModel, call, text};
use chicken_core::types::{AgentEvent, ReasoningEffort, ReasoningSummaryMode};
use chicken_core::wire::{CodexModel, ModelClient};
use clap::{Parser, Subcommand};
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

#[derive(Parser)]
#[command(
    name = "chicken",
    version,
    about = "Chat with Astra in the current directory. Protected credential paths are fenced by default (pass --yolo or run /yolo for unrestricted access)."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// Ask once and exit. Omit to chat interactively.
    prompt: Option<String>,
    /// Reasoning effort (default: the last one picked, else the model's default).
    #[arg(long, global = true, value_parser = parse_effort)]
    effort: Option<ReasoningEffort>,
    /// Model slug or prefix (default: the last one picked, else gpt-6.3-astra). `/model` lists them.
    #[arg(long, global = true)]
    model: Option<String>,
    /// Skip project MCP discovery.
    #[arg(long, global = true)]
    no_mcp: bool,
    /// Continue a previous conversation. Omit ID (`chicken -r`) to open the thread picker.
    #[arg(short = 'r', long, num_args = 0..=1, default_missing_value = "")]
    resume: Option<String>,
    /// Run an offline scripted turn through the real engine and QuickJS.
    #[arg(long, conflicts_with_all = ["prompt", "resume"])]
    demo: bool,
    /// Include tool result previews.
    #[arg(short, long, global = true)]
    verbose: bool,
    /// Disable local credential fence (allows reading/writing protected credential paths).
    #[arg(long, global = true)]
    yolo: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Search this directory's threads, or continue one by ID.
    Resume {
        id: Option<String>,
        /// Skip the picker and continue the most recently updated thread.
        #[arg(long, conflicts_with = "id")]
        last: bool,
    },
    /// Sign in with ChatGPT (default) or Google Antigravity, or set up Claude.
    Login {
        /// Use device sign-in instead of a local browser (e.g. over SSH).
        #[arg(long)]
        device: bool,
        /// Sign in to Google Antigravity (`agy acp --login`) for Gemini models.
        #[arg(long, conflicts_with = "device")]
        antigravity: bool,
        /// Install the adapter that connects Chicken to your own Claude Code. Uses the sign-in
        /// of `claude`.
        #[arg(long, conflicts_with_all = ["device", "antigravity"])]
        claude: bool,
    },
    /// Check local sign-in availability without requesting inference.
    Status,
    /// SSH into a remote host with a live local bridge for your Mac's microphone (`Ctrl+R`)
    /// and clipboard images (`Ctrl+V`). Example: `chicken ssh tens`.
    Ssh {
        /// Arguments forwarded directly to `ssh` (e.g. `tens`, `-A user@host`, `tens chicken`).
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Serve this machine's microphone and clipboard over loopback TCP.
    MicServe {
        /// Loopback address to listen on.
        #[arg(long, default_value = audio::DEFAULT_MIC_ADDR)]
        bind: String,
    },
}

/// `--demo` with `CHICKEN_DEMO_AGENTS` set: a background subagent that messages its parent,
/// works through a long silence, and sends its findings via `message("parent", ...)`.
fn demo_with_agent() -> Vec<(&'static str, Vec<chicken_core::testing::Step>)> {
    use chicken_core::testing::Step::Sleep;
    use serde_json::json;
    vec![
        // agent-1 turns (routed by its prompt so concurrent turns never race).
        (
            "Survey the crates",
            vec![
                text("Surveying the crates."),
                call("read", json!({ "path": "Cargo.toml" })),
                call("message", json!({ "to": "parent", "text": "Five crates. Reading each manifest next." })),
                Sleep(9000),
                call("read", json!({ "path": "crates/chicken-view/Cargo.toml" })),
                call("bash", json!({ "command": "ls crates" })),
            ],
        ),
        (
            "Survey the crates",
            vec![
                Sleep(1500),
                call(
                    "message",
                    json!({
                        "to": "parent",
                        "text": "chicken-core runs the engine, chicken-view reduces events for frontends, chicken-cli is the terminal app, chicken-mcp talks to MCP servers."
                    }),
                ),
            ],
        ),
        ("Survey the crates", vec![text("Sent crate summary to parent.")]),
        ("Survey the crates", vec![call("read", json!({ "path": "README.md" }))]),
        (
            "Survey the crates",
            vec![
                Sleep(3000),
                call("message", json!({ "to": "parent", "text": "Done. The README matches the crates." })),
            ],
        ),
        ("Survey the crates", vec![text("Sent README check to parent.")]),
        // Main thread turns.
        (
            "",
            vec![
                text("Starting a subagent on the crates while I check the toolchain."),
                call(
                    "agent",
                    json!({ "prompt": "Survey the crates and report what each one is for", "background": true, "fork": false }),
                ),
                call("bash", json!({ "command": "sleep 2 && cargo --version" })),
            ],
        ),
        ("", vec![text("Toolchain is fine. Waiting on agent-1.")]),
        ("", vec![text("agent-1 reported the crate layout.")]),
        ("", vec![text("agent-1 checked the README too.")]),
    ]
}

fn parse_effort(s: &str) -> Result<ReasoningEffort, String> {
    ReasoningEffort::from_str_loose(s)
        .filter(ReasoningEffort::is_api_level)
        .ok_or_else(|| "expected low, medium, high, xhigh or max".into())
}

/// The model and effort to start with: `--model`/`--effort`, else a resumed thread's recorded
/// model/provider, else what the user last picked (if the catalog still has it), else the
/// default model at its default effort. A `--model` the cached catalog lacks is looked up in
/// the live catalogs before giving up.
async fn starting_model(
    cli: &Cli,
    http: &reqwest::Client,
    home: &std::path::Path,
    cwd: &std::path::Path,
) -> Result<(Vec<ModelInfo>, ModelInfo, ReasoningEffort)> {
    let mut catalog = if cli.demo {
        models::cached_catalog(home)
    } else {
        models::cached_all_catalog(home)
    };
    let saved = if cli.demo {
        settings::Saved::default()
    } else {
        settings::load(home)
    };

    let resumed_target = cli.resume.as_deref().filter(|s| !s.is_empty()).map(|id| {
        (
            chicken_core::session::thread_provider(home, id),
            chicken_core::session::thread_model(home, id),
        )
    });

    let model = match &cli.model {
        Some(q) => {
            let found = chicken_view::models::resolve(&catalog, q).cloned();
            match found {
                Ok(m) => m,
                Err(_) if !cli.demo => {
                    let codex = models::fetch_catalog(http, home)
                        .await
                        .unwrap_or_else(|_| models::cached_catalog(home));
                    let agy = models::fetch_antigravity_catalog(cwd, home)
                        .await
                        .unwrap_or_else(|_| models::cached_antigravity_catalog(home));
                    let claude = models::fetch_claude_catalog(cwd, home)
                        .await
                        .unwrap_or_else(|_| models::cached_claude_catalog(home));
                    catalog = models::merge_catalogs([codex, agy, claude]);
                    chicken_view::models::resolve(&catalog, q)
                        .cloned()
                        .map_err(anyhow::Error::msg)?
                }
                Err(e) => anyhow::bail!(e),
            }
        }
        None => {
            if let Some((provider, Some(slug))) = resumed_target {
                catalog
                    .iter()
                    .find(|m| m.slug == slug)
                    .cloned()
                    .unwrap_or_else(|| {
                        let name = chicken_view::models::display_from_slug(&slug);
                        ModelInfo::unlisted(&slug, name, provider)
                    })
            } else {
                saved
                    .model
                    .as_deref()
                    .and_then(|s| catalog.iter().find(|m| m.slug == s))
                    .or_else(|| catalog.iter().find(|m| m.slug == chicken_core::types::DEFAULT_MODEL))
                    .cloned()
                    .unwrap_or_else(ModelInfo::default_model)
            }
        }
    };
    let effort = cli.effort.or(saved.effort).unwrap_or(model.default_effort);
    let effort = model.clamp_effort(effort);
    Ok((catalog, model, effort))
}

fn shell_quote_path(path: &std::path::Path) -> String {
    let s = path.to_string_lossy();
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'/' | b'-' | b'_' | b'.' | b'+' | b'@' | b':')
        })
    {
        s.into_owned()
    } else {
        format!("'{}'", s.replace('\'', "'\\''"))
    }
}

/// If `id` belongs to a different folder than `current_cwd`, copy `cd <dir> && chicken resume <id>`
/// to the clipboard, print it to the terminal, and return `true` so the caller exits cleanly.
fn handoff_other_folder(home: &std::path::Path, current_cwd: &std::path::Path, id: &str) -> bool {
    let Some(dir) = chicken_core::session::thread_cwd(home, id) else {
        return false;
    };
    let same = match (std::fs::canonicalize(&dir), std::fs::canonicalize(current_cwd)) {
        (Ok(a), Ok(b)) => a == b,
        _ => dir == current_cwd,
    };
    if same {
        return false;
    }
    let cmd = format!("cd {} && chicken resume {id}", shell_quote_path(&dir));
    if term::copy_to_clipboard(&cmd).is_ok() {
        eprintln!("Copied to clipboard:\n  {cmd}");
    } else {
        eprintln!("Run from that folder:\n  {cmd}");
    }
    true
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let mut cli = Cli::parse();
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(15))
        .build()?;
    let mut picked_resume = false;
    match cli.command.take() {
        Some(Command::Resume { id, last }) => {
            ensure!(
                !cli.demo && cli.resume.is_none(),
                "use resume without --demo or --resume"
            );
            cli.resume = if let Some(id) = id {
                Some(id)
            } else if last {
                let threads = chicken_core::session::recent_threads(
                    &auth::chicken_home(),
                    &std::env::current_dir()?,
                )?;
                let Some(first) = threads.first() else {
                    eprintln!("No threads here yet. Run chicken to start one.");
                    return Ok(ExitCode::SUCCESS);
                };
                Some(first.id.clone())
            } else {
                ensure!(
                    io::stdin().is_terminal() && io::stdout().is_terminal(),
                    "use chicken resume --last or supply a thread ID when piping"
                );
                let threads = chicken_core::session::all_threads(&auth::chicken_home())?;
                if threads.is_empty() {
                    eprintln!("No threads yet. Run chicken to start one.");
                    return Ok(ExitCode::SUCCESS);
                }
                let cwd = std::env::current_dir()?;
                let Some(id) = ui::picker::pick_thread(&threads, cwd).await? else {
                    return Ok(ExitCode::SUCCESS);
                };
                picked_resume = true;
                Some(id)
            };
        }
        Some(Command::Login {
            device,
            antigravity,
            claude,
        }) => {
            if claude {
                let info = chicken_core::runtime::install_claude_adapter(&auth::chicken_home()).await?;
                println!("Claude is set up: {info}. If you aren't signed in, run `claude auth login`.");
            } else if antigravity {
                chicken_core::runtime::run_antigravity_login().await?;
                println!("Signed in to Google Antigravity.");
            } else if device {
                auth::login_device(&http).await?;
                println!("Signed in to Chicken with ChatGPT.");
            } else {
                auth::login_pkce(&http).await?;
                println!("Signed in to Chicken with ChatGPT.");
            }
            return Ok(ExitCode::SUCCESS);
        }
        Some(Command::Status) => {
            let mut any_ok = false;
            match auth::load_credentials(&http).await {
                Ok(_) => {
                    let source = if auth::auth_file_path().exists() {
                        "Chicken"
                    } else {
                        "Codex CLI (read-only)"
                    };
                    println!("Codex (ChatGPT): available via {source} (not probed).");
                    any_ok = true;
                }
                Err(e) => println!("Codex (ChatGPT): unavailable ({e})"),
            }
            match chicken_core::runtime::antigravity_binary_status().await {
                Ok(info) => {
                    println!("Antigravity (Gemini ACP): {info} (reuses existing agy login).");
                    any_ok = true;
                }
                Err(e) => println!("Antigravity (Gemini ACP): unavailable ({e})"),
            }
            match chicken_core::runtime::claude_status(&auth::chicken_home()).await {
                Ok(info) => {
                    println!("Claude (ACP): {info} (uses the sign-in of `claude`).");
                    any_ok = true;
                }
                Err(e) => println!("Claude (ACP): unavailable ({e})"),
            }
            ensure!(any_ok, "no provider credentials or ACP runtime available");
            return Ok(ExitCode::SUCCESS);
        }
        Some(Command::Ssh { args }) => {
            return bridge::run_ssh(&args);
        }
        Some(Command::MicServe { bind }) => {
            audio::serve_mic(&bind)?;
            return Ok(ExitCode::SUCCESS);
        }
        None => {
            // `chicken -r` / `chicken --resume` without an ID opens the interactive thread picker.
            if cli.resume.as_deref() == Some("") {
                ensure!(
                    io::stdin().is_terminal() && io::stdout().is_terminal(),
                    "pass a thread ID or use chicken resume --last when piping"
                );
                let threads = chicken_core::session::all_threads(&auth::chicken_home())?;
                if threads.is_empty() {
                    eprintln!("No threads yet. Run chicken to start one.");
                    return Ok(ExitCode::SUCCESS);
                }
                let cwd = std::env::current_dir()?;
                let Some(id) = ui::picker::pick_thread(&threads, cwd).await? else {
                    return Ok(ExitCode::SUCCESS);
                };
                picked_resume = true;
                cli.resume = Some(id);
            }
        }
    }

    // In a terminal the demo opens the fullscreen chat; piped, it runs one scripted turn.
    let prompt = if cli.demo && !io::stdout().is_terminal() {
        Some("Run the offline demo".into())
    } else if cli.prompt.is_none() && !io::stdin().is_terminal() {
        Some(io::read_to_string(io::stdin())?)
    } else {
        cli.prompt.take()
    };
    ensure!(
        prompt.as_ref().is_none_or(|p| !p.trim().is_empty()),
        "empty prompt"
    );
    let demo_workspace;
    let codex_override: Option<Arc<dyn ModelClient>> =
        if cli.demo && std::env::var_os("CHICKEN_DEMO_AGENTS").is_some() {
            Some(Arc::new(ScriptedModel::routed_with_token_delay(
                demo_with_agent(),
                Duration::from_millis(40),
            )))
        } else if cli.demo {
            demo_workspace = demo::workspace()?;
            std::env::set_current_dir(demo_workspace.path().join("coop"))?;
            Some(Arc::new(ScriptedModel::with_token_delay(
                demo::script(),
                Duration::from_millis(30),
            )))
        } else {
            None
        };
    let home = auth::chicken_home();
    let cwd = std::env::current_dir()?;
    if picked_resume
        && let Some(id) = &cli.resume
        && handoff_other_folder(&home, &cwd, id)
    {
        return Ok(ExitCode::SUCCESS);
    }
    let fence = FenceMode::from_env_or_flag(cli.yolo);
    let interactive = prompt.is_none() && io::stdin().is_terminal() && io::stdout().is_terminal();
    let trust_workspace = if cli.demo {
        true
    } else {
        check_workspace_trust(&cwd, &home, interactive, fence.is_yolo())?
    };
    let (catalog, model_info, effort) = starting_model(&cli, &http, &home, &cwd).await?;
    if !cli.demo {
        match model_info.provider {
            ProviderKind::Codex => {
                auth::load_credentials(&http).await?;
            }
            ProviderKind::Antigravity => {
                chicken_core::runtime::antigravity_binary_status().await?;
            }
            ProviderKind::Claude => {
                chicken_core::runtime::claude_status(&home).await?;
            }
        }
    }
    let make_options = |cwd, model_info, effort, fence, trust_workspace, resume_session, initial_handoff| {
        RuntimeOptions {
            cwd,
            home: home.clone(),
            model_info,
            effort,
            summary_mode: ReasoningSummaryMode::Off,
            fast: false,
            resume_session,
            connect_mcp: !cli.no_mcp && !cli.demo && trust_workspace,
            http: http.clone(),
            fence,
            trust_workspace,
            codex_client: codex_override
                .clone()
                .or_else(|| Some(Arc::new(CodexModel::new(http.clone())) as Arc<dyn ModelClient>)),
            initial_handoff,
        }
    };
    let opts = make_options(
        cwd.clone(),
        model_info.clone(),
        effort,
        fence,
        trust_workspace,
        cli.resume.clone(),
        None,
    );
    let (mut engine, handle, mut events) = AgentRuntime::open(opts).await?;
    let Some(prompt) = prompt else {
        ensure!(
            io::stdout().is_terminal(),
            "pass a prompt to use redirected stdout"
        );
        let (mut handle, mut events) = (handle, events);
        let mut is_resumed = cli.resume.is_some();
        let mut current_catalog = catalog;
        loop {
            let chat_opts = app::ChatOptions {
                catalog: current_catalog.clone(),
                home: home.clone(),
                http: http.clone(),
                demo: cli.demo,
                resumed: is_resumed,
                verbose: cli.verbose,
            };
            // Keep a clone so live `/model`, effort, and `/yolo` changes carry into `/new` or `/resume`.
            let handle_ref = handle.clone();
            let result = app::chat(&mut engine, handle, events, chat_opts).await?;
            let (mut model_now, mut effort_now, yolo_now) = (
                handle_ref.model(),
                handle_ref.settings().effort,
                handle_ref.yolo(),
            );
            let empty_new = !engine.has_messages() && !is_resumed;
            let is_quit = matches!(result, app::Exit::Quit);
            let mut initial_handoff = None;
            let resume_session = match result {
                app::Exit::Quit => {
                    if engine.has_messages() && !cli.demo {
                        eprintln!("chicken resume {}", engine.session_id().await);
                    }
                    None
                }
                app::Exit::NewThread => None,
                app::Exit::OpenThread(thread) => Some(thread),
                app::Exit::SwitchProvider { model, effort } => {
                    if engine.has_messages() {
                        initial_handoff = Some(
                            engine
                                .build_provider_handoff(&handle_ref, &std::env::current_dir()?)
                                .await,
                        );
                    }
                    model_now = model;
                    effort_now = effort;
                    None
                }
            };
            let remove_dir = if empty_new && initial_handoff.is_none() {
                Some(engine.session_dir().await)
            } else {
                None
            };
            // Release this thread's writer lock & ACP process before opening/resuming another thread.
            engine.shutdown().await;
            drop(engine);
            if let Some(dir) = remove_dir {
                let _ = std::fs::remove_dir_all(dir);
            }
            if is_quit {
                return Ok(ExitCode::SUCCESS);
            }
            is_resumed = resume_session.is_some();
            let next_cwd = std::env::current_dir()?;
            if let Some(id) = &resume_session {
                if handoff_other_folder(&home, &next_cwd, id) {
                    return Ok(ExitCode::SUCCESS);
                }
                // Match the resumed thread's recorded provider and model.
                let resumed_provider = chicken_core::session::thread_provider(&home, id);
                if resumed_provider != model_now.provider {
                    current_catalog = models::cached_all_catalog(&home);
                    if let Some(slug) = chicken_core::session::thread_model(&home, id) {
                        model_now = current_catalog
                            .iter()
                            .find(|m| m.slug == slug)
                            .cloned()
                            .unwrap_or_else(|| {
                        let name = chicken_view::models::display_from_slug(&slug);
                        ModelInfo::unlisted(&slug, name, resumed_provider)
                    });
                    } else if resumed_provider == ProviderKind::Codex {
                        model_now = ModelInfo::default_model();
                    }
                    effort_now = model_now.clamp_effort(effort_now);
                }
            }
            let fence = if yolo_now {
                FenceMode::Yolo
            } else {
                FenceMode::Standard
            };
            // Re-evaluate workspace trust on every `/new`, `/resume`, or provider switch.
            let next_trust = if cli.demo {
                true
            } else {
                check_workspace_trust(&next_cwd, &home, interactive, fence.is_yolo())?
            };
            if !cli.demo {
                current_catalog = models::cached_all_catalog(&home);
            }
            let opts = make_options(
                next_cwd,
                model_now,
                effort_now,
                fence,
                next_trust,
                resume_session,
                initial_handoff,
            );
            (engine, handle, events) = AgentRuntime::open(opts).await?;
        }
    };

    let demo = if cli.demo { " · offline demo" } else { "" };
    let model_label = if chicken_view::models::is_default(&model_info.slug) {
        String::new()
    } else {
        format!("{} · ", chicken_view::models::short_name(&model_info.slug))
    };
    eprintln!("chicken{demo} · {model_label}{}", effort.as_wire());
    eprintln!("· Working…");
    let mut result = drive(
        engine.run_turn(&prompt, vec![]),
        &mut events,
        &handle,
        cli.verbose,
    )
    .await;
    let mut cancelled_in_wait = false;
    // Background commands and subagents wake the model when they finish, as in the fullscreen
    // client: don't leave while either is still working or its report is undelivered.
    while result.as_ref().is_ok_and(|r| !r.cancelled) {
        match next_one_shot_wakeup(&mut engine, &handle).await {
            OneShotWake::Wake(wake) => {
                result = drive(
                    engine.run_wakeup_turn(&wake),
                    &mut events,
                    &handle,
                    cli.verbose,
                )
                .await;
            }
            OneShotWake::Idle => break,
            OneShotWake::Cancelled => {
                cancelled_in_wait = true;
                break;
            }
        }
    }
    if !cli.demo {
        eprintln!("chicken resume {}", engine.session_id().await);
    }
    engine.shutdown().await;
    let report = result?;
    Ok(if report.cancelled || cancelled_in_wait {
        ExitCode::from(130)
    } else {
        ExitCode::SUCCESS
    })
}

/// Gate repo-level `.mcp.json` commands and `AGENTS.md`/`CLAUDE.md` behind a one-time
/// per-workspace trust check keyed by folder + content hash (`~/.chicken/trusted.json`).
fn check_workspace_trust(
    cwd: &std::path::Path,
    home: &std::path::Path,
    interactive: bool,
    yolo_mode: bool,
) -> Result<bool> {
    let manifest = inspect_workspace_trust(cwd);
    if manifest.is_empty() {
        return Ok(true);
    }
    let store = TrustStore::open(home);
    if store.is_trusted(&manifest) {
        return Ok(true);
    }
    if !interactive {
        if yolo_mode {
            return Ok(true);
        }
        eprintln!(
            "chicken: skipping untrusted repo config in {} (run interactively to trust, or pass --yolo)",
            manifest.root.display()
        );
        return Ok(false);
    }
    let mut err = io::stderr().lock();
    writeln!(err, "\nThis folder has project config that runs commands or adds instructions:")?;
    writeln!(err, "  root: {}", manifest.root.display())?;
    if !manifest.mcp_servers.is_empty() {
        writeln!(err, "  MCP servers (.mcp.json):")?;
        for (name, target) in &manifest.mcp_servers {
            writeln!(err, "    • {name}  {target}")?;
        }
    }
    if !manifest.instruction_files.is_empty() {
        writeln!(err, "  Instructions:")?;
        for p in &manifest.instruction_files {
            let shown = p.strip_prefix(&manifest.root).unwrap_or(p);
            writeln!(err, "    • {}", shown.display())?;
        }
    }
    write!(err, "\nTrust this workspace? [y/N] ")?;
    err.flush()?;
    drop(err);
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    let answer = line.trim().to_ascii_lowercase();
    if matches!(answer.as_str(), "y" | "yes") {
        store.trust(&manifest)?;
        Ok(true)
    } else {
        eprintln!("Continuing without project MCP servers or repo instructions.\n");
        Ok(false)
    }
}

/// How long a subagent that just went idle has to deliver its report: it clears its running
/// flag a moment before the report reaches the parent's inbox.
const REPORT_GRACE: Duration = Duration::from_millis(300);

/// Subagents (at any depth) still in a turn.
fn working_agents(handle: &RuntimeHandle) -> usize {
    handle.agents().iter().filter(|id| handle.agent_running(id)).count()
}

enum OneShotWake {
    Wake(chicken_core::engine::Wakeup),
    Idle,
    Cancelled,
}

/// One-shot mode, between turns: what wakes the model next, `Idle` when nothing is left
/// that could (no running jobs, no working subagents, no undelivered reports), or `Cancelled`
/// on Ctrl+C (stopping jobs and subagents).
async fn next_one_shot_wakeup(
    engine: &mut AgentRuntime,
    handle: &RuntimeHandle,
) -> OneShotWake {
    let mut said = String::new();
    loop {
        let jobs = engine.running_jobs().await;
        let agents = working_agents(handle);
        if jobs == 0 && agents == 0 {
            // Idle: only a report already on its way can still arrive.
            return match tokio::time::timeout(REPORT_GRACE, engine.next_wakeup()).await {
                Ok(wake) => OneShotWake::Wake(wake),
                Err(_) => OneShotWake::Idle,
            };
        }
        let mut waiting = Vec::new();
        if jobs > 0 {
            waiting.push(format!("{jobs} background command{}", if jobs == 1 { "" } else { "s" }));
        }
        if agents > 0 {
            waiting.push(format!("{agents} subagent{}", if agents == 1 { "" } else { "s" }));
        }
        let line = format!("· Waiting for {}…", waiting.join(" and "));
        if line != said {
            eprintln!("{line}");
            said = line;
        }
        tokio::select! {
            wake = engine.next_wakeup() => return OneShotWake::Wake(wake),
            // Re-check: a subagent may go idle without reporting (it already did once).
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = tokio::signal::ctrl_c() => {
                handle.kill_background_jobs().await;
                handle.detach_agents();
                return OneShotWake::Cancelled;
            }
        }
    }
}

/// Print one turn's events until it finishes; Ctrl+C cancels the turn.
async fn drive(
    run: impl std::future::Future<Output = Result<TurnReport>>,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>,
    handle: &RuntimeHandle,
    verbose: bool,
) -> Result<TurnReport> {
    tokio::pin!(run);
    let result = loop {
        tokio::select! {
            result = &mut run => break result,
            Some(event) = events.recv() => print_event(event, verbose)?,
            _ = tokio::signal::ctrl_c() => handle.cancel(),
        }
    };
    while let Ok(event) = events.try_recv() {
        print_event(event, verbose)?;
    }
    if let Ok(report) = &result {
        eprintln!("{}", receipt(report));
    }
    result
}

fn print_event(event: AgentEvent, verbose: bool) -> io::Result<()> {
    match event {
        AgentEvent::TextDelta { delta, .. } => {
            let mut out = io::stdout().lock();
            write!(out, "{delta}")?;
            out.flush()?;
        }
        AgentEvent::TextDone { .. } => writeln!(io::stdout().lock())?,
        other => {
            if let Some(line) = activity(other, verbose) {
                eprintln!("{line}");
            }
        }
    }
    Ok(())
}

fn receipt(report: &TurnReport) -> String {
    let status = if report.cancelled {
        "Interrupted"
    } else {
        "Done"
    };
    let mut line = match chicken_view::format::took(report.elapsed_ms) {
        Some(t) => format!("{status} in {t}"),
        None => status.to_owned(),
    };
    if !report.summary.is_empty() {
        line.push_str(" · ");
        line.push_str(&report.summary);
    }
    line
}

fn activity(event: AgentEvent, verbose: bool) -> Option<String> {
    use AgentEvent::*;
    Some(match event {
        ToolActivityFinished {
            settled_label,
            detail,
            ok,
            ..
        } => {
            let mut line = format!("  {} {settled_label}", if ok { "✓" } else { "!" });
            if !detail.is_empty() && (verbose || !ok) {
                line.push('\n');
                line.push_str(detail.trim_end());
            }
            line
        }
        CodeBlockExecuted {
            ok, output_preview, ..
        } if verbose || !ok => format!("  {output_preview}"),
        SteerInjected { text } => format!("↳ Steer injected: {text}"),
        BackgroundJobStarted { job_id, .. } => format!("  {job_id}: running in the background"),
        BackgroundJobCompleted {
            command,
            exit_code,
            duration_ms,
            ..
        } => format!(
            "  {}",
            chicken_view::session::job_row(&command, exit_code, duration_ms)
        ),
        CompactionStarted { background: false } => "· Compacting context…".into(),
        Compacted {
            tokens_before,
            tokens_after,
            waited_ms,
            ..
        } => format!(
            "  {}",
            chicken_view::session::compaction_divider_text(
                tokens_before,
                (tokens_after > 0).then_some(tokens_after),
                false,
                waited_ms,
            )
        ),
        Error { message } => format!("! {message}"),
        _ => return None,
    })
}
