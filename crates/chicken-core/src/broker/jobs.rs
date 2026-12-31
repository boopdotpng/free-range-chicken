//! Background job table, lifecycle tracking, handover, and `jobs` control tool.
use super::ToolBroker;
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
    pub run_id: Option<u64>,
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
    pub(super) run_id: Option<u64>,
    pub(super) command: String,
    pub(super) started: Instant,
    pub(super) log_path: PathBuf,
    pub(super) stdin: Mutex<Option<ChildStdin>>,
    pub(super) stdout_buf: PipeBuffer,
    pub(super) stderr_buf: PipeBuffer,
    pub(super) done: std::sync::Mutex<JobExit>,
    pub(super) done_notify: Arc<Notify>,
    pub(super) kill_tx: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    /// Who hears about completion: the engine that started the job, or whoever adopted it.
    /// Held while sending so a handover can't lose a notification.
    pub(super) owner: std::sync::Mutex<mpsc::UnboundedSender<JobNotification>>,
}

impl LiveJob {
    fn is_running(&self) -> bool {
        self.done.lock().unwrap().is_none()
    }

    fn status(&self) -> (bool, Option<i32>, u64) {
        match *self.done.lock().unwrap() {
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
        Some(job.status())
    }

    async fn running_jobs_snapshot(&self) -> Vec<Arc<LiveJob>> {
        self.jobs
            .lock()
            .await
            .values()
            .filter(|j| j.is_running())
            .cloned()
            .collect()
    }

    /// IDs of jobs currently still running.
    pub async fn running_job_ids(&self) -> Vec<String> {
        self.running_jobs_snapshot()
            .await
            .into_iter()
            .map(|j| j.id.clone())
            .collect()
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
        self.job_table.running_jobs_snapshot().await.len()
    }

    /// `job 3 \`cargo build\` · 2m 10s` for each job still running.
    pub async fn running_job_lines(&self) -> Vec<String> {
        let mut out: Vec<String> = self
            .job_table
            .running_jobs_snapshot()
            .await
            .into_iter()
            .map(|j| {
                let secs = j.started.elapsed().as_secs();
                format!("job {} `{}` · running {}m {}s", j.id, j.command, secs / 60, secs % 60)
            })
            .collect();
        out.sort();
        out
    }

    pub async fn kill_all_jobs(&self) -> usize {
        let targets: Vec<Arc<LiveJob>> = self.job_table.jobs.lock().await.values().cloned().collect();
        let mut killed_count = 0usize;
        let mut unfinished = Vec::new();
        for j in targets {
            if !j.is_running() {
                continue;
            }
            let tx = j.kill_tx.lock().await.take();
            if let Some(tx) = tx
                && tx.send(()).is_ok()
            {
                killed_count += 1;
            }
            unfinished.push(j);
        }
        // Wait briefly for ALL still-running job tasks (including ones killed just before via
        // `jobs("kill")`) to finish persisting exit/output to `runs.sqlite`.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        for j in &unfinished {
            if j.is_running() {
                let notified = j.done_notify.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                if j.is_running() {
                    let _ = tokio::time::timeout_at(deadline, notified).await;
                }
            }
        }
        killed_count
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
                        let (running, exit, elapsed) = j.status();
                        arr.push(json!({
                            "job_id": j.id,
                            "run_id": j.run_id,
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
                    let (running, exit, elapsed) = j.status();
                    let o = pipe_text(&j.stdout_buf).await;
                    let e = pipe_text(&j.stderr_buf).await;
                    let clean_o = crate::runs::scrub_terminal_noise(&o);
                    let clean_e = crate::runs::scrub_terminal_noise(&e);
                    Ok(json!({
                        "job_id": j.id,
                        "run_id": j.run_id,
                        "running": running,
                        "exit": exit,
                        "elapsed_ms": elapsed,
                        "tail": clip_shell_output(&clean_o, &clean_e, 4000),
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
                            bail!("job {id} has no open stdin (requires bash {{stdin: true}})");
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
                    let j = jobs
                        .get(id)
                        .cloned()
                        .ok_or_else(|| anyhow!("unknown job {id}"))?;
                    // Drop the global JobTable lock before awaiting `j.stdin` so a blocked
                    // `jobs("input")` write never deadlocks `kill_all_jobs()` or other job ops.
                    drop(jobs);
                    let gen0 = self.cancel_gen();
                    let was_open = tokio::select! {
                        mut stdin = j.stdin.lock() => stdin.take().is_some(),
                        _ = self.cancelled_since(gen0) => bail!("interrupted by user"),
                    };
                    Ok(json!({ "ok": true, "closed": id, "was_open": was_open }))
                }
                "kill" => {
                    let id = job_id.ok_or_else(|| anyhow!("job_id required"))?;
                    let j = jobs.get(id).ok_or_else(|| anyhow!("unknown job {id}"))?;
                    let done = *j.done.lock().unwrap();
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

