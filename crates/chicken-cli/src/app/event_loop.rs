//! Top-level interactive terminal event loop (`chat`).
use super::{
    App, ChatOptions, Exit, FreshCatalog, Next, Pane, Start, cwd_label, session_attachments, voice,
};
use crate::images::Gallery;
use crate::mascot;
use crate::term::{self, Term};
use crate::ui::agents::AgentDock;
use crate::ui::usage::UsageFetch;
use anyhow::Result;
use chicken_core::engine::TurnReport;
use chicken_core::runtime::{AgentRuntime, RuntimeHandle};
use chicken_core::types::AgentEvent;
use chicken_view::tuning::WHEEL_ROWS;
use chicken_view::{Session, Tone};
use crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers, MouseButton, MouseEventKind};
use futures_util::StreamExt;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::sync::mpsc::{self, UnboundedReceiver};
use voice::Voice;

const USER_SHELL_MAX_CAPTURE: usize = 2 * 1024 * 1024;

#[cfg(unix)]
fn kill_shell_group(pgid: Option<u32>) {
    if let Some(pid) = pgid {
        unsafe {
            libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
        }
    }
}

#[cfg(not(unix))]
fn kill_shell_group(_pgid: Option<u32>) {}

fn spawn_pipe_reader<R: tokio::io::AsyncRead + Unpin + Send + 'static>(
    mut reader: R,
    tx: mpsc::UnboundedSender<Vec<u8>>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if tx.send(buf[..n].to_vec()).is_err() {
                        break;
                    }
                }
            }
        }
    })
}

async fn sleep_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending().await,
    }
}

#[cfg(unix)]
async fn recv_signal(sig: &mut Option<tokio::signal::unix::Signal>) {
    if let Some(s) = sig.as_mut() {
        s.recv().await;
    } else {
        std::future::pending::<()>().await;
    }
}

#[cfg(not(unix))]
async fn recv_signal(_sig: &mut Option<()>) {
    std::future::pending::<()>().await;
}

/// Drain immediately queued terminal events, coalescing bursts of wheel scrolls, drags, and
/// resizes into a single update so SSH / macOS trackpad flicks don't trigger a full redraw per
/// 1-row tick. Uses synchronous `crossterm::event::poll(ZERO)` rather than `EventStream`
/// `now_or_never()` so `EventStream`'s internal waker is never poisoned with a no-op waker.
fn handle_input_batch(first: Event, app: &mut App) -> Next {
    let mut batch = Vec::with_capacity(16);
    batch.push(first);
    while batch.len() < 128 {
        if let Some(ev) = app.pending_input.pop_front() {
            batch.push(ev);
        } else {
            break;
        }
    }
    let mut stream_closed = false;
    while batch.len() < 128 {
        match crossterm::event::poll(Duration::ZERO) {
            Ok(true) => match crossterm::event::read() {
                Ok(ev) => batch.push(ev),
                Err(_) => {
                    stream_closed = true;
                    break;
                }
            },
            Ok(false) => break,
            Err(_) => {
                stream_closed = true;
                break;
            }
        }
    }

    let mut continuous_only = true;
    let mut pending_scroll: Option<(u16, i32)> = None;
    let mut pending_drag: Option<Event> = None;
    let mut pending_resize: Option<Event> = None;

    let flush_scroll = |pending: &mut Option<(u16, i32)>, app: &mut App| {
        if let Some((row, delta)) = pending.take() {
            app.scroll_delta(row, delta);
        }
    };
    let flush_drag = |pending: &mut Option<Event>, app: &mut App| {
        if let Some(ev) = pending.take() {
            let _ = app.input(ev);
        }
    };
    let flush_resize = |pending: &mut Option<Event>, app: &mut App| {
        if let Some(ev) = pending.take() {
            let _ = app.input(ev);
        }
    };

    let mut iter = batch.into_iter();
    while let Some(ev) = iter.next() {
        match ev {
            Event::Mouse(m)
                if matches!(m.kind, MouseEventKind::ScrollUp | MouseEventKind::ScrollDown) =>
            {
                flush_drag(&mut pending_drag, app);
                flush_resize(&mut pending_resize, app);
                let step = if m.kind == MouseEventKind::ScrollUp {
                    WHEEL_ROWS
                } else {
                    -WHEEL_ROWS
                };
                match &mut pending_scroll {
                    Some((row, delta)) => {
                        *row = m.row;
                        *delta = delta.saturating_add(step);
                    }
                    None => pending_scroll = Some((m.row, step)),
                }
            }
            Event::Mouse(m) if m.kind == MouseEventKind::Drag(MouseButton::Left) => {
                flush_scroll(&mut pending_scroll, app);
                flush_resize(&mut pending_resize, app);
                pending_drag = Some(Event::Mouse(m));
            }
            Event::Resize(..) => {
                flush_scroll(&mut pending_scroll, app);
                flush_drag(&mut pending_drag, app);
                pending_resize = Some(ev);
            }
            other => {
                continuous_only = false;
                flush_scroll(&mut pending_scroll, app);
                flush_drag(&mut pending_drag, app);
                flush_resize(&mut pending_resize, app);
                let next = app.input(other);
                if !matches!(next, Next::Stay) {
                    // Preserve any already-drained events in exact FIFO order so type-ahead after
                    // Enter (or during `/compact` / SSH bursts) is never lost.
                    let rest: Vec<Event> = iter.collect();
                    for rem in rest.into_iter().rev() {
                        app.pending_input.push_front(rem);
                    }
                    app.frame_due = None;
                    return next;
                }
            }
        }
    }
    flush_scroll(&mut pending_scroll, app);
    flush_drag(&mut pending_drag, app);
    flush_resize(&mut pending_resize, app);
    if stream_closed {
        return Next::Quit;
    }

    if continuous_only {
        if app.dirty {
            let min_interval = app.scroll_frame_interval();
            let now = Instant::now();
            let next_slot = app.last_draw + min_interval;
            if now < next_slot {
                app.frame_due = Some(next_slot);
            } else {
                app.frame_due = None;
            }
        }
    } else {
        app.frame_due = None;
    }
    Next::Stay
}

/// The interactive chat. Returns why it exited: quit, `/new`, `/resume`, or provider switch.
pub async fn chat(
    engine: &mut AgentRuntime,
    handle: RuntimeHandle,
    mut events: UnboundedReceiver<AgentEvent>,
    opts: ChatOptions,
) -> Result<Exit> {
    let fresh_catalog = Arc::new(Mutex::new(FreshCatalog::default()));
    let cwd = std::env::current_dir()?;
    if !opts.demo {
        // Refresh every backend's catalog quietly in the background.
        let (slot, http, home) = (fresh_catalog.clone(), opts.http.clone(), opts.home.clone());
        tokio::spawn(async move {
            if let Ok(models) = chicken_core::models::fetch_catalog(&http, &home).await {
                slot.lock().unwrap().codex = Some(models);
            }
        });
        let (slot, cwd_bg, home) = (fresh_catalog.clone(), cwd.clone(), opts.home.clone());
        tokio::spawn(async move {
            if let Ok(models) = chicken_core::models::fetch_antigravity_catalog(&cwd_bg, &home).await {
                slot.lock().unwrap().antigravity = Some(models);
            }
        });
        let (slot, cwd_bg, home) = (fresh_catalog.clone(), cwd.clone(), opts.home.clone());
        tokio::spawn(async move {
            if let Ok(models) = chicken_core::models::fetch_claude_catalog(&cwd_bg, &home).await {
                slot.lock().unwrap().claude = Some(models);
            }
        });
    }
    let mouse = std::env::var_os("CHICKEN_NO_MOUSE").is_none();
    let (term, _restore) = Term::enter(mouse)?;
    let (initial_light, auto_follow_os) = term.detect_light_mode();
    term.detect_math();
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
    let restored = root_session.restore(engine.display_history());
    root_session.restore_subagents(engine.restored_subagents());
    // Loading usage discovers subagents by opening every local thread header.
    // A fresh UUID cannot have prior calls or children.
    if opts.resumed {
        let prior = chicken_core::session::load_session_usage(&opts.home, &sid);
        if prior.calls > 0 {
            root_session.seed_usage(prior);
        }
    }
    main_pane.composer.model.skip_images(restored);
    main_pane
        .composer
        .model
        .skip_audio(voice::restored_audio(engine.display_history()));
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
        jobs_focused: false,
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
        intro: Instant::now(),
        dirty: true,
        last_draw: Instant::now(),
        is_ssh: std::env::var_os("SSH_CONNECTION").is_some()
            || std::env::var_os("SSH_TTY").is_some(),
        frame_due: None,
        pending_input: VecDeque::new(),
        last_scroll: None,
        last_scroll_view: None,
        voice: Voice::default(),
        catalog: opts.catalog,
        fresh_catalog,
        home: opts.home,
        persist: !opts.demo,
        mouse,
        bottom_row: None,
        screen_height: crossterm::terminal::size().map_or(24, |s| s.1),
        focused: true,
        overlay_rect: None,
        selection: None,
        selected_text: String::new(),
        toast: None,
        stash: saved_stash,
        stash_browse: None,
        http: opts.http,
        thread_title: saved_title,
        title_requested: false,
        title_tx,
        account_usage,
        usage_tx,
        btw_cancel: None,
        follow_os_theme,
    };
    crate::ui::highlight::preload();
    let mut keys = EventStream::new();
    #[cfg(unix)]
    let (mut sigterm, mut sighup) = (
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok(),
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup()).ok(),
    );
    #[cfg(not(unix))]
    let (mut sigterm, mut sighup): (Option<()>, Option<()>) = (None, None);
    // Both loops prioritize terminal input over background updates. While a turn is
    // running, drain up to 64 engine events per frame to keep up with streaming text.
    let mut background = async |app: &mut App, events: &mut UnboundedReceiver<AgentEvent>, batch: usize| -> Next {
        tokio::select! {
            biased;
            _ = recv_signal(&mut sigterm) => return Next::Quit,
            _ = recv_signal(&mut sighup) => return Next::Quit,
            Some(msg) = loaded.recv() => return app.loaded(msg),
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
        let idle = if let Some(ev) = app.pending_input.pop_front() {
            handle_input_batch(ev, &mut app)
        } else if let Some(raw) = app.root().queue.pop_next_turn_front() {
            Next::Send(raw)
        } else {
            app.draw()?;
            tokio::select! {
                biased;
                input = keys.next() => match input {
                    Some(Ok(input)) => handle_input_batch(input, &mut app),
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
                app.last_scroll_view = None;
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
            Next::SwitchProvider(model, effort) => {
                app.shutdown_background().await;
                return Ok(Exit::SwitchProvider { model, effort });
            }
            Next::Send(raw) => match app.command(&raw).await {
                Some(start) => start,
                None => continue,
            },
            Next::Shell(cmd) => {
                let idx = app.root().push_shell_running(&cmd);
                app.dirty = true;
                app.draw()?;
                let shell_bin = std::env::var("SHELL")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "/bin/sh".to_owned());
                let mut command = tokio::process::Command::new(&shell_bin);
                command
                    .arg("-c")
                    .arg(&cmd)
                    .current_dir(&app.cwd)
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped());
                #[cfg(unix)]
                command.process_group(0);
                match command.spawn() {
                    Err(e) => {
                        let msg = format!("Failed to start {shell_bin}: {e}");
                        app.root().update_shell(idx, &msg, None, false, false);
                        engine.record_user_shell(&cmd, &msg, None, false).await;
                        app.dirty = true;
                    }
                    Ok(mut child) => {
                        let pgid = child.id();
                        let (chunk_tx, mut chunk_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                        let out_task = child
                            .stdout
                            .take()
                            .map(|r| spawn_pipe_reader(r, chunk_tx.clone()));
                        let err_task = child
                            .stderr
                            .take()
                            .map(|r| spawn_pipe_reader(r, chunk_tx.clone()));
                        drop(chunk_tx);
                        let mut raw_bytes: Vec<u8> = Vec::new();
                        let mut truncated_bytes = false;
                        let mut interrupted = false;
                        let mut quit_after = false;
                        let mut exit_code: Option<i32> = None;

                        let append_chunk = |buf: &mut Vec<u8>, trunc: &mut bool, chunk: Vec<u8>| {
                            if buf.len() < USER_SHELL_MAX_CAPTURE {
                                let room = USER_SHELL_MAX_CAPTURE - buf.len();
                                let take = chunk.len().min(room);
                                buf.extend_from_slice(&chunk[..take]);
                                if take < chunk.len() {
                                    *trunc = true;
                                }
                            } else {
                                *trunc = true;
                            }
                        };

                        loop {
                            app.draw()?;
                            tokio::select! {
                                biased;
                                status = child.wait() => {
                                    if let Ok(st) = status {
                                        exit_code = st.code();
                                    }
                                    break;
                                }
                                Some(chunk) = chunk_rx.recv() => {
                                    append_chunk(&mut raw_bytes, &mut truncated_bytes, chunk);
                                    while let Ok(more) = chunk_rx.try_recv() {
                                        append_chunk(&mut raw_bytes, &mut truncated_bytes, more);
                                    }
                                    let text = String::from_utf8_lossy(&raw_bytes);
                                    let clean = chicken_core::runs::scrub_terminal_noise(&text);
                                    app.root().update_shell(idx, &clean, None, true, false);
                                    app.dirty = true;
                                }
                                input = keys.next() => match input {
                                    Some(Ok(Event::Key(k))) if k.kind != KeyEventKind::Release => {
                                        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
                                        if k.code == KeyCode::Esc
                                            || (ctrl && matches!(k.code, KeyCode::Char('c') | KeyCode::Char('d')))
                                        {
                                            kill_shell_group(pgid);
                                            let _ = child.kill().await;
                                            let _ = tokio::time::timeout(
                                                Duration::from_millis(300),
                                                child.wait(),
                                            ).await;
                                            interrupted = true;
                                            break;
                                        }
                                        if ctrl && k.code == KeyCode::Char('o') {
                                            app.details = !app.details;
                                            app.dirty = true;
                                        } else if matches!(k.code, KeyCode::PageUp | KeyCode::PageDown) {
                                            let _ = app.input(Event::Key(k));
                                        }
                                    }
                                    Some(Ok(ev @ (Event::Mouse(_) | Event::Resize(..)))) => {
                                        let _ = handle_input_batch(ev, &mut app);
                                    }
                                    Some(Ok(_)) => {}
                                    _ => {
                                        kill_shell_group(pgid);
                                        let _ = child.kill().await;
                                        interrupted = true;
                                        quit_after = true;
                                        break;
                                    }
                                },
                                next = background(&mut app, &mut events, 16) => {
                                    if matches!(next, Next::Quit) {
                                        kill_shell_group(pgid);
                                        let _ = child.kill().await;
                                        interrupted = true;
                                        quit_after = true;
                                        break;
                                    }
                                }
                            }
                        }
                        if let Some(t) = out_task {
                            let _ = tokio::time::timeout(Duration::from_millis(200), t).await;
                        }
                        if let Some(t) = err_task {
                            let _ = tokio::time::timeout(Duration::from_millis(200), t).await;
                        }
                        while let Ok(chunk) = chunk_rx.try_recv() {
                            append_chunk(&mut raw_bytes, &mut truncated_bytes, chunk);
                        }
                        let mut text = String::from_utf8_lossy(&raw_bytes).into_owned();
                        if truncated_bytes {
                            text.push_str("\n... [output truncated at 2 MiB]");
                        }
                        let clean = chicken_core::runs::scrub_terminal_noise(&text).into_owned();
                        app.root()
                            .update_shell(idx, &clean, exit_code, false, interrupted);
                        engine
                            .record_user_shell(&cmd, &clean, exit_code, interrupted)
                            .await;
                        app.dirty = true;
                        if quit_after {
                            app.shutdown_background().await;
                            return Ok(Exit::Quit);
                        }
                    }
                }
                continue;
            }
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
            // The last request never went out; resume directly on existing history without
            // fabricating an extra user message.
            Next::PastCeiling => {
                app.note("↳ Continuing past the ceiling at 2× cost", Tone::Muted);
                Start::ContinuePastCeiling
            }
            Next::KillJobs => {
                let n = app.handle.kill_background_jobs().await;
                let msg = match n {
                    0 => "No background commands running".to_owned(),
                    1 => "Stopped 1 background command".to_owned(),
                    n => format!("Stopped {n} background commands"),
                };
                app.note(msg, Tone::Accent);
                continue;
            }
        };
        app.root().begin_turn(Instant::now());
        app.dirty = true;
        let mut run: Pin<Box<dyn Future<Output = Result<TurnReport>> + '_>> = match start {
            Start::User(ref prompt, images, audio) => Box::pin(engine.run_turn_media(prompt, images, audio)),
            Start::Wake(ref wake) => Box::pin(engine.run_wakeup_turn(wake)),
            Start::ContinuePastCeiling => Box::pin(engine.continue_past_ceiling()),
        };
        // Keep steers, Esc, scrolling and Vim live during a turn. Poll `run` FIRST in the biased
        // select before draining `pending_input` so `engine.shared.input.running` is already true
        // when type-ahead after Enter (`"a\rb\r"` or `"a\r\x1b"`) is processed.
        let result = loop {
            if app.pending_input.is_empty() {
                app.draw()?;
            }
            let next = tokio::select! {
                biased;
                result = &mut run => break result,
                _ = std::future::ready(()), if !app.pending_input.is_empty() => {
                    let ev = app.pending_input.pop_front().unwrap();
                    handle_input_batch(ev, &mut app)
                }
                input = keys.next() => match input {
                    Some(Ok(input)) => handle_input_batch(input, &mut app),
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
                    app.last_scroll_view = None;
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
