//! Top-level interactive terminal event loop (`chat`).
use super::{
    App, ChatOptions, Exit, Next, Pane, Start, cwd_label, session_attachments, voice,
};
use crate::diff::DiffTracker;
use crate::images::Gallery;
use crate::mascot;
use crate::term::{self, Term};
use crate::ui::agents::AgentDock;
use crate::ui::usage::UsageFetch;
use anyhow::Result;
use chicken_core::engine::{Engine, EngineHandle, TurnReport};
use chicken_core::types::AgentEvent;
use chicken_view::{Session, Tone};
use crossterm::event::EventStream;
use futures_util::StreamExt;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::{self, UnboundedReceiver};
use voice::Voice;

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

/// The interactive chat. Returns why it exited: quit, `/new`, or `/resume` / subagent thread.
pub async fn chat(
    engine: &mut Engine,
    handle: EngineHandle,
    mut events: UnboundedReceiver<AgentEvent>,
    opts: ChatOptions,
) -> Result<Exit> {
    let fresh_catalog = Arc::new(Mutex::new(None));
    if !opts.demo {
        // Refresh the catalog quietly; `/model` picks it up when it lands.
        let (slot, http, home) = (fresh_catalog.clone(), opts.http.clone(), opts.home.clone());
        tokio::spawn(async move {
            if let Ok(models) = chicken_core::models::fetch_catalog(&http, &home).await {
                *slot.lock().unwrap() = Some(models);
            }
        });
    }
    let mouse = std::env::var_os("CHICKEN_NO_MOUSE").is_none();
    let (term, _restore) = Term::enter(mouse)?;
    let (initial_light, auto_follow_os) = term.detect_light_mode();
    crate::ui::theme::set_light(initial_light);
    let follow_os_theme = Arc::new(std::sync::atomic::AtomicBool::new(auto_follow_os));
    let (tx, mut theme_rx) = mpsc::unbounded_channel();
    {
        let follow = follow_os_theme.clone();
        tokio::spawn(async move {
            let mut last = initial_light;
            let poll = if cfg!(target_os = "macos") {
                Duration::from_secs(2)
            } else {
                Duration::from_secs(5)
            };
            // Startup already checked the OS; don't poll again until the first delay.
            loop {
                tokio::select! {
                    _ = tx.closed() => break, // also stop polling on /new or /resume
                    _ = tokio::time::sleep(poll) => {}
                }
                if !follow.load(std::sync::atomic::Ordering::Relaxed) {
                    continue;
                }
                if let Ok(Some(cur)) = tokio::task::spawn_blocking(term::os_light_mode).await
                    && cur != last
                {
                    last = cur;
                    if tx.send(cur).is_err() {
                        break;
                    }
                }
            }
        });
    }
    let (loaded_tx, mut loaded) = mpsc::unbounded_channel();
    let (title_tx, mut titles) = mpsc::unbounded_channel();
    let (usage_tx, mut usage_rx) = mpsc::unbounded_channel();
    let cwd = std::env::current_dir()?;
    let (diff, mut diff_rx) = DiffTracker::spawn(cwd.clone());
    let sid = engine.session_id().await;
    let saved_title = chicken_core::session::load_thread_title(&opts.home, &sid);
    let saved_stash = if opts.demo {
        Vec::new()
    } else {
        chicken_core::session::load_thread_stash(&opts.home, &sid)
    };
    let mut root_session = Session::new();
    let mut main_pane = Pane::new(Some(cwd_label(&cwd)));
    let reduced_motion = std::env::var_os("CHICKEN_REDUCED_MOTION").is_some();
    if !reduced_motion {
        main_pane.transcript.pose = 0;
    }
    let restored = root_session.restore(engine.history());
    // Loading usage discovers subagents by opening every local thread header.
    // A fresh UUID cannot have prior calls or children.
    if opts.resumed {
        let (prior_usage, prior_calls) = chicken_core::session::load_session_usage(&opts.home, &sid);
        if prior_calls > 0 {
            root_session.seed_usage(prior_usage, prior_calls);
        }
    }
    main_pane.composer.model.skip_images(restored);
    main_pane
        .composer
        .model
        .skip_audio(voice::restored_audio(engine.history()));
    handle.enable_question_ui();
    let account_usage = Arc::new(Mutex::new(if opts.demo {
        UsageFetch::Demo
    } else {
        UsageFetch::Loading
    }));
    let mut app = App {
        term,
        root_session,
        main_pane,
        active_agent: None,
        agent_panes: HashMap::new(),
        dock: AgentDock::default(),
        questions: VecDeque::new(),
        overlay: None,
        gallery: Gallery::new(loaded_tx),
        handle,
        attachments: session_attachments(&sid),
        cwd,
        details: opts.verbose,
        quit_until: None,
        quit_confirm: false,
        reduced_motion,
        followups: VecDeque::new(),
        intro: Instant::now(),
        dirty: true,
        last_draw: Instant::now(),
        voice: Voice::default(),
        catalog: opts.catalog,
        fresh_catalog,
        home: opts.home,
        persist: !opts.demo,
        mouse,
        bottom_row: None,
        footer_cols: None,
        screen_height: crossterm::terminal::size().map_or(24, |s| s.1),
        focused: true,
        overlay_rect: None,
        selection: None,
        selected_text: String::new(),
        toast: None,
        stash: saved_stash,
        stash_browse: None,
        stash_row: None,
        http: opts.http,
        thread_title: saved_title,
        title_requested: false,
        title_tx,
        account_usage,
        usage_tx,
        btw_cancel: None,
        follow_os_theme,
        diff,
    };
    crate::ui::highlight::preload();
    let mut keys = EventStream::new();
    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    #[cfg(unix)]
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok();
    // Both loops prioritize terminal input over background updates. While a turn is
    // running, drain up to 64 engine events per frame to keep up with streaming text.
    let mut background = async |app: &mut App, events: &mut UnboundedReceiver<AgentEvent>, batch: usize| -> Next {
        tokio::select! {
            biased;
            _ = async {
                #[cfg(unix)]
                if let Some(s) = sigterm.as_mut() {
                    s.recv().await;
                    return;
                }
                std::future::pending::<()>().await
            } => return Next::Quit,
            _ = async {
                #[cfg(unix)]
                if let Some(s) = sighup.as_mut() {
                    s.recv().await;
                    return;
                }
                std::future::pending::<()>().await
            } => return Next::Quit,
            Some(msg) = loaded.recv() => return app.loaded(msg),
            Some(stat) = diff_rx.recv() => {
                app.diff.stat = Some(stat);
                app.dirty = true;
            }
            Some(title) = titles.recv() => {
                app.thread_title = Some(title);
                app.dirty = true;
            }
            Some(()) = usage_rx.recv() => app.dirty = true,
            Some(light) = theme_rx.recv() => app.dirty |= crate::ui::theme::set_light(light),
            Some(ev) = events.recv() => {
                app.event(ev);
                for _ in 1..batch {
                    let Ok(ev) = events.try_recv() else { break };
                    app.event(ev);
                }
            }
            _ = sleep_until(app.deadline()) => app.timer(),
        }
        Next::Stay
    };
    loop {
        let idle = if let Some(raw) = app.followups.pop_front() {
            app.root().queue.next_turn_sent();
            Next::Send(raw)
        } else {
            app.draw()?;
            tokio::select! {
                biased;
                input = keys.next() => match input {
                    Some(Ok(input)) => app.input(input),
                    _ => Next::Quit,
                },
                // A background command exited or a subagent wrote: wake the model.
                wake = engine.next_wakeup() => Next::Wake(wake),
                next = background(&mut app, &mut events, 1) => next,
            }
        };
        if !matches!(idle, Next::Stay | Next::EditDraft) {
            app.main_pane.transcript.pose = mascot::CUES.len();
        }
        let start = match idle {
            Next::Stay => continue,
            Next::EditDraft => {
                let text = app.draft_text();
                let result = app.term.suspend(term::vim(&text)).await?;
                app.edited(result);
                continue;
            }
            Next::Quit => {
                app.shutdown_background().await;
                return Ok(Exit::Quit);
            }
            Next::NewThread => {
                app.shutdown_background().await;
                return Ok(Exit::NewThread);
            }
            Next::OpenThread(id) => {
                app.shutdown_background().await;
                return Ok(Exit::OpenThread(id));
            }
            Next::Send(raw) if matches!(raw.trim(), "/quit" | "/exit") => {
                app.shutdown_background().await;
                return Ok(Exit::Quit);
            }
            Next::Send(raw) => match app.command(&raw).await {
                Some(start) => start,
                None => continue,
            },
            Next::Wake(wake) => {
                app.root().apply_wakeup(&wake);
                Start::Wake(wake)
            }
            Next::Compact => {
                app.show_toast("Compacting context…");
                app.draw()?;
                let res = engine.compact().await;
                while let Ok(ev) = events.try_recv() {
                    app.event(ev);
                }
                match res {
                    Ok(()) => {
                        app.root().context_full = false;
                        app.show_toast("✓ Context compacted");
                    }
                    Err(e) => app.note(format!("! Compact: {e:#}"), Tone::Error),
                }
                app.dirty = true;
                continue;
            }
            // The last request never went out; ask the model to carry on from its history.
            Next::PastCeiling => {
                engine.allow_past_ceiling();
                app.note("↳ Continuing past the ceiling at 2× cost", Tone::Muted);
                Start::User("Continue.".into(), Vec::new(), Vec::new())
            }
        };
        app.root().begin_turn(Instant::now());
        app.dirty = true;
        let mut run: Pin<Box<dyn Future<Output = Result<TurnReport>> + '_>> = match start {
            Start::User(ref prompt, images, audio) => Box::pin(engine.run_turn_media(prompt, images, audio)),
            Start::Wake(ref wake) => Box::pin(engine.run_wakeup_turn(wake)),
        };
        // Keep steers, Esc, scrolling and Vim live during a turn.
        let result = loop {
            app.draw()?;
            let next = tokio::select! {
                biased;
                result = &mut run => break result,
                input = keys.next() => match input {
                    Some(Ok(input)) => app.input(input),
                    _ => Next::Quit,
                },
                next = background(&mut app, &mut events, 64) => next,
            };
            match next {
                Next::Quit => {
                    app.handle.cancel();
                    app.shutdown_background().await;
                    let _ = run.await;
                    return Ok(Exit::Quit);
                }
                Next::EditDraft => {
                    let text = app.draft_text();
                    // Vim owns the TTY, but the model and its tools keep going.
                    let (edited, done) = {
                        let edit = app.term.suspend(term::vim(&text));
                        tokio::pin!(edit);
                        tokio::select! {
                            edited = &mut edit => (edited?, None),
                            result = &mut run => (edit.await?, Some(result)),
                        }
                    };
                    app.edited(edited);
                    if let Some(result) = done {
                        break result;
                    }
                }
                _ => {}
            }
        };
        drop(run);
        while let Ok(ev) = events.try_recv() {
            app.event(ev);
        }
        app.finish_turn(&result);
    }
}
