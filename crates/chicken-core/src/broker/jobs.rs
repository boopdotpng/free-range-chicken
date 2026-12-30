//! Background job table, lifecycle tracking, handover, and `jobs` control tool.
use super::{ToolBroker, truncate_one_line};
use super::bash::{clip_shell_output, pipe_text};
use crate::types::ActivityCategory;
use anyhow::{Result, anyhow, bail};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Instant;
use tokio::io::AsyncWriteExt;
use tokio::process::ChildStdin;
use tokio::sync::{Mutex, Notify, mpsc};

#[derive(Debug, Clone)]
pub struct JobNotification {
    pub job_id: String,
    pub command: String,
    pub exit_code: Option<i32>,
    pub duration_ms: u64,
    pub tail: String,
    pub log_path: String,
}

pub(super) type JobExit = Option<(Option<i32>, u64)>;
pub(super) type PipeBuffer = Arc<Mutex<Vec<u8>>>;

pub(super) struct LiveJob {
    pub(super) id: String,
    pub(super) command: String,
    pub(super) started: Instant,
    pub(super) log_path: PathBuf,
    pub(super) stdin: Mutex<Option<ChildStdin>>,
    pub(super) stdout_buf: PipeBuffer,
    pub(super) stderr_buf: PipeBuffer,
    pub(super) done: Mutex<JobExit>,
    pub(super) kill_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// Who hears about completion: the engine that started the job, or whoever adopted it.
    /// Held while sending so a handover can't lose a notification.
    pub(super) owner: std::sync::Mutex<mpsc::UnboundedSender<JobNotification>>,
}

impl LiveJob {
    async fn status(&self) -> (bool, Option<i32>, u64) {
        match *self.done.lock().await {
            Some((exit, dur)) => (false, exit, dur),
            None => (true, None, self.started.elapsed().as_millis() as u64),
        }
    }
}

pub struct JobTable {
    pub(super) jobs: Mutex<HashMap<String, Arc<LiveJob>>>,
    pub(super) seq: AtomicU64,
    pub(super) notify: Arc<Notify>,
}

impl Default for JobTable {
    fn default() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            seq: AtomicU64::new(1),
            notify: Arc::new(Notify::new()),
        }
    }
}

impl JobTable {
    pub fn notify(&self) -> Arc<Notify> {
        self.notify.clone()
    }

    /// Snapshot of a single job's status: `None` if unknown, else `Some((running, exit_code, duration_ms))`.
    pub async fn job_status(&self, id: &str) -> Option<(bool, Option<i32>, u64)> {
        let job = self.jobs.lock().await.get(id).cloned()?;
        Some(job.status().await)
    }

    /// IDs of jobs currently still running.
    pub async fn running_job_ids(&self) -> Vec<String> {
        let jobs: Vec<Arc<LiveJob>> = self.jobs.lock().await.values().cloned().collect();
        let mut out = Vec::new();
        for j in jobs {
            if j.done.lock().await.is_none() {
                out.push(j.id.clone());
            }
        }
        out
    }
}


impl ToolBroker {
    /// Share `table` with another broker (a subagent shares its parent's).
    pub fn with_job_table(mut self, table: Arc<JobTable>) -> Self {
        self.job_table = table;
        self
    }

    pub fn job_table(&self) -> Arc<JobTable> {
        self.job_table.clone()
    }

    /// Redirect completion notices for jobs this broker started to `to`, e.g. when a subagent
    /// finishes and its parent adopts its still-running jobs.
    pub async fn hand_over_jobs(&self, to: &mpsc::UnboundedSender<JobNotification>) -> usize {
        let mut moved = 0;
        for j in self.job_table.jobs.lock().await.values() {
            let mut owner = j.owner.lock().unwrap();
            if owner.same_channel(&self.job_done_tx) {
                *owner = to.clone();
                moved += 1;
            }
        }
        moved
    }

    /// Jobs still running anywhere in this engine's tree.
    pub async fn running_jobs(&self) -> usize {
        let mut n = 0;
        for j in self.job_table.jobs.lock().await.values() {
            n += usize::from(j.done.lock().await.is_none());
        }
        n
    }

    /// `job 3 \`cargo build\` · 2m 10s` for each job still running.
    pub async fn running_job_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for j in self.job_table.jobs.lock().await.values() {
            if j.done.lock().await.is_none() {
                let secs = j.started.elapsed().as_secs();
                out.push(format!("job {} `{}` · running {}m {}s", j.id, j.command, secs / 60, secs % 60));
            }
        }
        out.sort();
        out
    }

    pub async fn kill_all_jobs(&self) -> usize {
        let jobs = self.job_table.jobs.lock().await;
        let mut killed = 0;
        for j in jobs.values() {
            if let Some(tx) = j.kill_tx.lock().await.take() {
                let _ = tx.send(());
                killed += 1;
            }
        }
        killed
    }

    pub async fn active_jobs_summary(&self) -> String {
        let jobs = self.job_table.jobs.lock().await;
        let mut lines = Vec::new();
        for j in jobs.values() {
            let done = *j.done.lock().await;
            if done.is_none() {
                lines.push(format!(
                    "- {} (running {}s): {}",
                    j.id,
                    j.started.elapsed().as_secs(),
                    truncate_one_line(&j.command, 80)
                ));
            }
        }
        lines.join("\n")
    }

    pub async fn jobs_control(
        &self,
        action: &str,
        job_id: Option<&str>,
        input: Option<&str>,
        from_code_mode: bool,
    ) -> Result<Value> {
        let activity = self.emit_start(
            ActivityCategory::Jobs,
            format!("jobs:{action}"),
            job_id.map(|s| s.to_string()),
            from_code_mode,
        );
        let res: Result<Value> = async {
            let jobs = self.job_table.jobs.lock().await;
            match action {
                "list" => {
                    let mut arr = Vec::new();
                    for j in jobs.values() {
                        let (running, exit, elapsed) = j.status().await;
                        arr.push(json!({
                            "job_id": j.id,
                            "command": j.command,
                            "running": running,
                            "exit": exit,
                            "elapsed_ms": elapsed,
                            "log": j.log_path.display().to_string()
                        }));
                    }
                    Ok(Value::Array(arr))
                }
                "status" => {
                    let id = job_id.ok_or_else(|| anyhow!("job_id required"))?;
                    let j = jobs.get(id).ok_or_else(|| anyhow!("unknown job {id}"))?;
                    let (running, exit, elapsed) = j.status().await;
                    let o = pipe_text(&j.stdout_buf).await;
                    let e = pipe_text(&j.stderr_buf).await;
                    Ok(json!({
                        "job_id": j.id,
                        "running": running,
                        "exit": exit,
                        "elapsed_ms": elapsed,
                        "tail": clip_shell_output(&o, &e, 4000),
                        "log": j.log_path.display().to_string()
                    }))
                }
                "input" => {
                    let id = job_id.ok_or_else(|| anyhow!("job_id required"))?;
                    let data = input.ok_or_else(|| anyhow!("input required"))?;
                    let j = jobs
                        .get(id)
                        .cloned()
                        .ok_or_else(|| anyhow!("unknown job {id}"))?;
                    // Release the global JobTable lock before awaiting the child pipe so a full
                    // pipe buffer never deadlocks `kill`, `status`, or new background jobs.
                    drop(jobs);
                    let gen0 = self.cancel_gen();
                    let write_fut = async {
                        let mut stdin = j.stdin.lock().await;
                        let Some(s) = stdin.as_mut() else {
                            bail!("job {id} has no open stdin (start bash with {{stdin: true}} to send input)");
                        };
                        s.write_all(data.as_bytes()).await?;
                        s.flush().await?;
                        Ok::<_, anyhow::Error>(())
                    };
                    tokio::select! {
                        res = write_fut => res?,
                        _ = self.cancelled_since(gen0) => bail!("interrupted by user"),
                    }
                    Ok(json!({ "ok": true, "bytes_written": data.len() }))
                }
                "close" => {
                    let id = job_id.ok_or_else(|| anyhow!("job_id required"))?;
                    let j = jobs.get(id).ok_or_else(|| anyhow!("unknown job {id}"))?;
                    let was_open = j.stdin.lock().await.take().is_some();
                    Ok(json!({ "ok": true, "closed": id, "was_open": was_open }))
                }
                "kill" => {
                    let id = job_id.ok_or_else(|| anyhow!("job_id required"))?;
                    let j = jobs.get(id).ok_or_else(|| anyhow!("unknown job {id}"))?;
                    let done = *j.done.lock().await;
                    if let Some((exit, _)) = done {
                        return Ok(json!({
                            "ok": false,
                            "killed": false,
                            "already_exited": true,
                            "exit": exit
                        }));
                    }
                    if let Some(tx) = j.kill_tx.lock().await.take() {
                        let _ = tx.send(());
                        Ok(json!({ "ok": true, "killed": id }))
                    } else {
                        Ok(json!({
                            "ok": false,
                            "killed": false,
                            "already_exited": true
                        }))
                    }
                }
                other => bail!("unknown jobs action '{other}' (expected list|status|input|close|kill)"),
            }
        }
        .await;

        activity.report(format!("jobs {action}"), res)
    }
}


pub(super) fn kill_process_group(pgid: Option<u32>) {
    if let Some(pid) = pgid {
        // SAFETY: plain syscall; a stale pgid just returns ESRCH.
        unsafe {
            libc::killpg(pid as libc::pid_t, libc::SIGKILL);
        }
    }
}

