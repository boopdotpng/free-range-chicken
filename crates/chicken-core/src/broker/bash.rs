//! Shell execution (`bash`), pipe capture, and stderr-weighted output clipping.
use super::jobs::{LiveJob, PipeBuffer, kill_process_group};
use super::{JobNotification, ToolBroker, truncate_one_line};
use crate::security::{self, FenceMode};
use crate::types::{ActivityCategory, AgentEvent};
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::fs;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BashResult {
    pub exit: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub duration_ms: u64,
    pub log: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
}


impl ToolBroker {
    /// Applies the current credential fence without prompting; preserves explicit `exit` codes.
    /// By default stdin is `/dev/null` so tools like `rg` don't hang; set `stdin_pipe: true` to
    /// open a writable stdin pipe for `jobs("input", ...)`.
    pub async fn bash_run(
        &self,
        command: &str,
        cwd_override: Option<&str>,
        timeout_ms: Option<u64>,
        stdin_pipe: bool,
        from_code_mode: bool,
    ) -> Result<BashResult> {
        let dir = cwd_override
            .map(|c| self.resolve_path(c))
            .unwrap_or_else(|| self.cwd.clone());
        let grace = Duration::from_millis(timeout_ms.unwrap_or(10_000));
        let gen0 = self.cancel_gen();
        let short_cmd = truncate_one_line(command, 72);
        let activity = self.emit_start(
            ActivityCategory::Bash,
            "Running",
            // Enough for a frontend to find the real command behind a `cd …; export …` preamble.
            Some(command.trim().chars().take(600).collect()),
            from_code_mode,
        );

        let started = activity.started;
        self.stats.commands.fetch_add(1, Ordering::SeqCst);
        let shell = crate::profile::resolve_shell();
        let mode = self.fence_mode();
        let already_fenced = std::env::var_os("CHICKEN_SANDBOX_ACTIVE").is_some();
        let mut applied_fence = false;
        let mut cmd = {
            #[cfg(target_os = "macos")]
            {
                if mode == FenceMode::Standard && !already_fenced {
                    let user_home = dirs::home_dir()
                        .ok_or_else(|| anyhow!("cannot determine home directory for Seatbelt sandbox"))?;
                    let profile = security::seatbelt_profile(&user_home, &self.chicken_home);
                    let mut c = Command::new("/usr/bin/sandbox-exec");
                    c.args(["-p", &profile, &shell, "-c", command]);
                    applied_fence = true;
                    c
                } else {
                    let mut c = Command::new(&shell);
                    c.arg("-c").arg(command);
                    c
                }
            }
            #[cfg(target_os = "linux")]
            {
                if mode == FenceMode::Standard
                    && !already_fenced
                    && let Some(bwrap) = security::find_bwrap()
                    && let Some(user_home) = dirs::home_dir()
                {
                    let mut c = Command::new(bwrap);
                    c.args(security::bwrap_args(&user_home, &self.chicken_home));
                    c.args(["--", &shell, "-c", command]);
                    applied_fence = true;
                    c
                } else {
                    let mut c = Command::new(&shell);
                    c.arg("-c").arg(command);
                    c
                }
            }
            #[cfg(not(any(target_os = "macos", target_os = "linux")))]
            {
                let mut c = Command::new(&shell);
                c.arg("-c").arg(command);
                c
            }
        };
        if applied_fence {
            cmd.env("CHICKEN_SANDBOX_ACTIVE", "1");
        }
        cmd.current_dir(&dir)
            // Own process group so interrupt/kill takes down the whole tree, not just the shell.
            .process_group(0)
            // Never block on a pager or an interactive editor.
            .env("PAGER", "cat")
            .env("GIT_PAGER", "cat")
            .env("GIT_EDITOR", "true")
            .env("CHICKEN", "1")
            // Strip shell-startup/behavior overrides that can hijack non-interactive bash.
            .env_remove("BASH_ENV")
            .env_remove("ENV")
            .env_remove("CDPATH")
            .env_remove("POSIXLY_CORRECT")
            .env_remove("SHELLOPTS")
            .env_remove("BASHOPTS")
            // Null stdin by default so tools that auto-detect piped stdin (like `rg <pat>` without
            // a path) search the workspace instead of blocking forever waiting for EOF. Opt in via
            // `{stdin: true}` when intending to feed `jobs("input", ...)`.
            .stdin(if stdin_pipe { Stdio::piped() } else { Stdio::null() })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child: Child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                activity.finish(
                    format!("Bash spawn failed: {short_cmd}"),
                    e.to_string(),
                    false,
                );
                return Err(e.into());
            }
        };

        let pgid = child.id();
        let stdin = child.stdin.take();
        let live_log: Arc<std::sync::Mutex<Option<fs::File>>> =
            Arc::new(std::sync::Mutex::new(None));

        let (stdout_buf, out_task) = capture(child.stdout.take().unwrap(), live_log.clone());
        let (stderr_buf, err_task) = capture(child.stderr.take().unwrap(), live_log.clone());

        let wait_res = tokio::select! {
            r = tokio::time::timeout(grace, child.wait()) => r,
            _ = self.cancelled_since(gen0) => {
                kill_process_group(pgid);
                let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
                let _ = tokio::time::timeout(Duration::from_millis(300), out_task).await;
                let _ = tokio::time::timeout(Duration::from_millis(300), err_task).await;
                let out_str = pipe_text(&stdout_buf).await;
                let err_str = pipe_text(&stderr_buf).await;
                activity.finish(format!("Interrupted `{short_cmd}`"), clip_shell_output(&out_str, &err_str, 600), false);
                bail!(
                    "interrupted by user after {}ms\n{}",
                    started.elapsed().as_millis(),
                    clip_shell_output(&out_str, &err_str, 2000)
                );
            }
        };

        match wait_res {
            Ok(Ok(status)) => {
                let _ = tokio::time::timeout(Duration::from_millis(500), out_task).await;
                let _ = tokio::time::timeout(Duration::from_millis(500), err_task).await;
                let duration_ms = started.elapsed().as_millis() as u64;
                let out_str = pipe_text(&stdout_buf).await;
                let mut err_str = pipe_text(&stderr_buf).await;
                let exit = status.code();
                #[cfg(unix)]
                let signal = std::os::unix::process::ExitStatusExt::signal(&status);
                #[cfg(not(unix))]
                let signal: Option<i32> = None;
                let ok = exit == Some(0);
                if !ok
                    && let Some(hint) =
                        security::bash_fence_hint(command, &err_str, &self.chicken_home, mode)
                {
                    if !err_str.is_empty() && !err_str.ends_with('\n') {
                        err_str.push('\n');
                    }
                    err_str.push_str(hint);
                    err_str.push('\n');
                }
                let combined = format!(
                    "$ {command}\n[exit={:?} signal={:?} | {duration_ms}ms]\n--- stdout ---\n{out_str}\n--- stderr ---\n{err_str}\n",
                    exit, signal
                );
                let log_path = self.session.lock().await.save_log("bash", &combined);
                let settled = if ok {
                    format!("Ran `{short_cmd}`")
                } else if let Some(sig) = signal {
                    format!("`{short_cmd}` killed by signal {sig}")
                } else {
                    format!("`{short_cmd}` exited {}", exit.unwrap_or(-1))
                };
                activity.finish(settled, clip_shell_output(&out_str, &err_str, 1200), ok);
                Ok(BashResult {
                    exit,
                    signal,
                    stdout: out_str,
                    stderr: err_str,
                    duration_ms,
                    log: log_path.display().to_string(),
                    job_id: None,
                })
            }
            Ok(Err(e)) => {
                activity.finish(
                    format!("Bash wait failed: {short_cmd}"),
                    e.to_string(),
                    false,
                );
                Err(e.into())
            }
            Err(_) => {
                // Exceeded grace window: auto-promote to a reactive background job!
                let seq = self.job_table.seq.fetch_add(1, Ordering::SeqCst);
                let job_id = format!("job_{seq}");
                let log_path = self
                    .session
                    .lock()
                    .await
                    .logs_dir
                    .join(format!("{job_id}.log"));
                // Seed the live log file immediately with whatever has already streamed so
                // clicking the background job in the TUI shows live output right away.
                if let Ok(mut f) = fs::File::create(&log_path) {
                    use std::io::Write as _;
                    let _ = writeln!(f, "$ {command}");
                    for buf in [&stdout_buf, &stderr_buf] {
                        let _ = f.write_all(&buf.lock().await);
                    }
                    let _ = f.flush();
                    *live_log.lock().unwrap() = Some(f);
                }
                let (kill_tx, mut kill_rx) = tokio::sync::oneshot::channel();

                let job = Arc::new(LiveJob {
                    id: job_id.clone(),
                    command: command.to_string(),
                    started,
                    log_path: log_path.clone(),
                    stdin: Mutex::new(stdin),
                    stdout_buf: stdout_buf.clone(),
                    stderr_buf: stderr_buf.clone(),
                    done: Mutex::new(None),
                    kill_tx: Mutex::new(Some(kill_tx)),
                    owner: std::sync::Mutex::new(self.job_done_tx.clone()),
                });
                self.job_table.jobs.lock().await.insert(job_id.clone(), job.clone());
                let _ = self.events_tx.send(AgentEvent::BackgroundJobStarted {
                    job_id: job_id.clone(),
                    command: command.to_string(),
                    log_path: log_path.display().to_string(),
                });

                let ev_tx = self.events_tx.clone();
                let job_notify = self.job_table.notify.clone();

                tokio::spawn(async move {
                    let exit_code = tokio::select! {
                        _ = &mut kill_rx => {
                            kill_process_group(pgid);
                            let _ = child.wait().await;
                            None
                        }
                        st = child.wait() => st.ok().and_then(|s| s.code()),
                    };
                    let _ = tokio::time::timeout(Duration::from_millis(500), out_task).await;
                    let _ = tokio::time::timeout(Duration::from_millis(500), err_task).await;
                    // Close the live streaming handle before writing the final structured log.
                    *live_log.lock().unwrap() = None;
                    let dur = started.elapsed().as_millis() as u64;
                    let o = pipe_text(&job.stdout_buf).await;
                    let e = pipe_text(&job.stderr_buf).await;
                    let full = format!(
                        "$ {command}\n[exit={:?} | {dur}ms]\n--- stdout ---\n{o}\n--- stderr ---\n{e}\n",
                        exit_code,
                        command = job.command
                    );
                    let _ = fs::write(&job.log_path, &full);
                    *job.done.lock().await = Some((exit_code, dur));
                    job_notify.notify_waiters();
                    let tail = clip_shell_output(&o, &e, 3000);
                    let _ = ev_tx.send(AgentEvent::BackgroundJobCompleted {
                        job_id: job.id.clone(),
                        command: job.command.clone(),
                        exit_code,
                        duration_ms: dur,
                    });
                    let _ = job.owner.lock().unwrap().send(JobNotification {
                        job_id: job.id.clone(),
                        command: job.command.clone(),
                        exit_code,
                        duration_ms: dur,
                        tail,
                        log_path: job.log_path.display().to_string(),
                    });
                });

                let partial_out = pipe_text(&stdout_buf).await;
                let partial_err = pipe_text(&stderr_buf).await;
                let duration_ms = started.elapsed().as_millis() as u64;
                activity.finish(
                    format!("Backgrounded `{short_cmd}` → {job_id}"),
                    clip_shell_output(&partial_out, &partial_err, 600),
                    true,
                );
                Ok(BashResult {
                    exit: None,
                    signal: None,
                    stdout: partial_out,
                    stderr: partial_err,
                    duration_ms,
                    log: log_path.display().to_string(),
                    job_id: Some(job_id),
                })
            }
        }
    }
}

pub(super) async fn pipe_text(buf: &PipeBuffer) -> String {
    String::from_utf8_lossy(&buf.lock().await).into_owned()
}

/// Drain a child pipe into its own buffer and optional live log file.
fn capture(
    mut pipe: impl tokio::io::AsyncRead + Unpin + Send + 'static,
    log: Arc<std::sync::Mutex<Option<fs::File>>>,
) -> (PipeBuffer, tokio::task::JoinHandle<()>) {
    use std::io::Write;
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let buf = bytes.clone();
    let task = tokio::spawn(async move {
        let mut chunk = [0u8; 8192];
        while let Ok(n) = pipe.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            let slice = &chunk[..n];
            buf.lock().await.extend_from_slice(slice);
            if let Ok(mut f) = log.lock()
                && let Some(file) = f.as_mut()
            {
                let _ = file.write_all(slice);
                let _ = file.flush();
            }
        }
    });
    (bytes, task)
}

/// 2:1 stderr-weighted head/tail clipping (stolen from autolith's shell-output.lisp).
pub fn clip_shell_output(stdout: &str, stderr: &str, max_bytes: usize) -> String {
    let clipped = stdout.len() + stderr.len() > max_bytes;
    let err_budget = if !clipped {
        stderr.len()
    } else if stderr.is_empty() {
        0
    } else if stdout.is_empty() {
        max_bytes
    } else {
        (max_bytes * 2) / 3
    };
    let out_budget = max_bytes - err_budget;
    let mut s = if out_budget == 0 {
        String::new()
    } else {
        head_tail_clip(stdout, out_budget)
    };
    if err_budget > 0 {
        if !s.is_empty() && !s.ends_with('\n') {
            s.push('\n');
        }
        s.push_str("[stderr]\n");
        if stderr.len() <= err_budget {
            s.push_str(stderr);
        } else {
            s.push_str(&head_tail_clip(stderr, err_budget));
        }
    }
    s
}

pub fn head_tail_clip(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let head_len = max_bytes / 3;
    let tail_len = max_bytes.saturating_sub(head_len);
    let head_end = text.floor_char_boundary(head_len);
    let tail_start = text.ceil_char_boundary(text.len().saturating_sub(tail_len));
    let omitted = tail_start.saturating_sub(head_end);
    let total_lines = text.bytes().filter(|&b| b == b'\n').count() + 1;
    let head_lines = text[..head_end].bytes().filter(|&b| b == b'\n').count() + 1;
    let omitted_lines = text[head_end..tail_start]
        .bytes()
        .filter(|&b| b == b'\n')
        .count();
    let tail_first_line = (head_lines + omitted_lines).min(total_lines);
    let marker = if total_lines > 2 && omitted_lines > 0 {
        format!(
            "... [showing lines 1–{head_lines} and {tail_first_line}–{total_lines} of {total_lines} · omitted {omitted_lines} lines, {omitted} bytes] ..."
        )
    } else {
        format!("... [omitted {omitted} bytes] ...")
    };
    format!("{}\n{marker}\n{}", &text[..head_end], &text[tail_start..])
}

