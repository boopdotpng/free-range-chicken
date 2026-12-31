//! Persistent, addressable shell run history (`runs.sqlite`), content-addressed zstd blobs,
//! bounded dirty-file snapshots, unified diffs, and deterministic terminal noise scrubbing.

use crate::security::{self, FenceMode};
use anyhow::{Context, Result, anyhow, bail};
use chrono::Utc;
use regex::Regex;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use similar::{ChangeTag, TextDiff};
use std::borrow::Cow;
use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::Duration;

/// Cap each stored stdout/stderr stream at 16 MiB so a runaway command can't exhaust disk.
const MAX_STREAM_BLOB_BYTES: usize = 16 * 1024 * 1024;
/// Cap dirty-file snapshots per run.
const MAX_SNAPSHOT_FILES: usize = 200;
const MAX_SNAPSHOT_FILE_BYTES: u64 = 1024 * 1024;
/// Short timeout for best-effort git inspection so `bash` never stalls on huge repos.
const GIT_SNAPSHOT_TIMEOUT: Duration = Duration::from_millis(300);
const ZSTD_LEVEL: i32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunRecord {
    pub id: u64,
    pub ts: String,
    pub agent: String,
    pub cmd: String,
    pub cwd: String,
    pub exit: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    pub running: bool,
    pub duration_ms: Option<u64>,
    pub stdout_bytes: u64,
    pub stderr_bytes: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    pub dirty_files: usize,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunFilter {
    pub command: Option<String>,
    pub grep: Option<String>,
    pub exit: Option<i32>,
    pub agent: Option<String>,
    #[serde(deserialize_with = "deserialize_opt_run_id")]
    pub since: Option<u64>,
    pub limit: Option<usize>,
}

fn deserialize_opt_run_id<'de, D>(deserializer: D) -> std::result::Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val: Option<serde_json::Value> = Option::deserialize(deserializer)?;
    match val {
        None | Some(serde_json::Value::Null) => Ok(None),
        Some(serde_json::Value::Number(n)) => n
            .as_u64()
            .ok_or_else(|| serde::de::Error::custom("since must be a positive integer"))
            .map(Some),
        Some(serde_json::Value::String(s)) => {
            let t = s.trim().trim_start_matches('#');
            t.parse::<u64>()
                .map(Some)
                .map_err(|_| serde::de::Error::custom(format!("invalid run id {s:?}")))
        }
        Some(other) => Err(serde::de::Error::custom(format!(
            "since must be an integer or \"#id\", got {other}"
        ))),
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutputOptions {
    /// `"both"` (default), `"stdout"`, or `"stderr"`.
    pub stream: Option<String>,
    pub grep: Option<String>,
    /// 1-based inclusive start line.
    pub start: Option<usize>,
    /// 1-based inclusive end line.
    pub end: Option<usize>,
    /// Return only the last N lines.
    pub tail: Option<usize>,
    /// When true, return exact stored bytes without ANSI / `\r` scrubbing.
    pub raw: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiffOptions {
    pub stream: Option<String>,
    pub file: Option<String>,
    pub files: Option<bool>,
    pub context: Option<usize>,
    pub raw: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SnapshotSummary {
    pub id: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub head: Option<String>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
    pub files: Vec<String>,
}

/// Sentinel prefixes in `run_files.sha256` for files that existed dirty at run time but were
/// not stored verbatim (prevents silent fallback to stale `git show HEAD`).
const OMITTED_PREFIX: &str = "__OMITTED__:";

#[derive(Debug, Clone)]
pub enum SnapshotEntry {
    Bytes(Vec<u8>),
    Deleted,
    Omitted(&'static str),
}

#[derive(Debug, Default, Clone)]
pub struct CapturedSnapshot {
    pub git_head: Option<String>,
    /// True when git dirty inspection timed out or failed (prevents silent fallback to stale HEAD).
    pub incomplete: bool,
    /// Relative workspace path -> captured bytes, deleted marker, or omitted reason.
    pub files: Vec<(String, SnapshotEntry)>,
}

pub struct RunStore {
    conn: Mutex<Connection>,
}

impl RunStore {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)
            .with_context(|| format!("failed opening run store {}", path.display()))?;
        conn.busy_timeout(Duration::from_millis(5000))?;
        // Cold concurrent opens can race on initial WAL switch / DDL even with `busy_timeout`;
        // retry transient SQLITE_BUSY / SQLITE_LOCKED errors briefly during bootstrap.
        let init_sql = "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             CREATE TABLE IF NOT EXISTS blobs (
                 sha256  TEXT PRIMARY KEY,
                 raw_len INTEGER NOT NULL,
                 data    BLOB NOT NULL
             );
             CREATE TABLE IF NOT EXISTS runs (
                 id           INTEGER PRIMARY KEY AUTOINCREMENT,
                 session_id   TEXT NOT NULL,
                 agent        TEXT NOT NULL,
                 ts           TEXT NOT NULL,
                 cwd          TEXT NOT NULL,
                 command      TEXT NOT NULL,
                 exit_code    INTEGER,
                 signal       INTEGER,
                 duration_ms  INTEGER,
                 running      INTEGER NOT NULL DEFAULT 0,
                 stdout_sha   TEXT,
                 stderr_sha   TEXT,
                 stdout_bytes INTEGER NOT NULL DEFAULT 0,
                 stderr_bytes INTEGER NOT NULL DEFAULT 0,
                 git_head     TEXT,
                 snapshot_incomplete INTEGER NOT NULL DEFAULT 0
             );
             CREATE TABLE IF NOT EXISTS run_files (
                 run_id  INTEGER NOT NULL,
                 path    TEXT NOT NULL,
                 sha256  TEXT NOT NULL,
                 PRIMARY KEY (run_id, path)
             );
             CREATE TABLE IF NOT EXISTS touched_paths (
                 path TEXT PRIMARY KEY
             );
             CREATE INDEX IF NOT EXISTS idx_run_files_run ON run_files(run_id);";
        let mut last_err = None;
        for attempt in 0..20 {
            match conn.execute_batch(init_sql) {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(rusqlite::Error::SqliteFailure(e, _))
                    if matches!(
                        e.code,
                        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                    ) =>
                {
                    last_err = Some(rusqlite::Error::SqliteFailure(e, None));
                    std::thread::sleep(Duration::from_millis(10 + attempt * 10));
                }
                Err(e) => return Err(e.into()),
            }
        }
        if let Some(e) = last_err {
            return Err(e.into());
        }
        // Safe migration for stores created before `snapshot_incomplete` existed.
        let _ = conn.execute(
            "ALTER TABLE runs ADD COLUMN snapshot_incomplete INTEGER NOT NULL DEFAULT 0",
            [],
        );
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Persist a canonical path touched by `write`/`edit` so untracked files survive `/resume`.
    pub fn record_touched_path(&self, path: &Path) {
        let Ok(conn) = self.conn.lock() else { return };
        let _ = conn.execute(
            "INSERT OR IGNORE INTO touched_paths (path) VALUES (?1)",
            params![path.display().to_string()],
        );
    }

    /// Load previously persisted touched paths for this thread chain.
    pub fn touched_paths(&self) -> Vec<PathBuf> {
        let Ok(conn) = self.conn.lock() else {
            return Vec::new();
        };
        let Ok(mut stmt) = conn.prepare("SELECT path FROM touched_paths") else {
            return Vec::new();
        };
        stmt.query_map([], |r| r.get::<_, String>(0))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .map(PathBuf::from)
            .collect()
    }

    /// Mark any orphaned `running = 1` rows as no longer running when the root engine opens the
    /// store fresh after a crash or restart.
    pub fn reconcile_orphaned_running(&self) {
        let Ok(conn) = self.conn.lock() else { return };
        let _ = conn.execute("UPDATE runs SET running = 0 WHERE running = 1", []);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_completed(
        &self,
        session_id: &str,
        agent: &str,
        cwd: &Path,
        command: &str,
        exit: Option<i32>,
        signal: Option<i32>,
        duration_ms: u64,
        stdout: &str,
        stderr: &str,
        snapshot: &CapturedSnapshot,
    ) -> Result<u64> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out_sha = store_stream_blob(&tx, stdout)?;
        let err_sha = store_stream_blob(&tx, stderr)?;
        tx.execute(
            "INSERT INTO runs (
                session_id, agent, ts, cwd, command, exit_code, signal, duration_ms, running,
                stdout_sha, stderr_sha, stdout_bytes, stderr_bytes, git_head, snapshot_incomplete
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                session_id,
                agent,
                Utc::now().to_rfc3339(),
                cwd.display().to_string(),
                command,
                exit,
                signal,
                duration_ms as i64,
                out_sha,
                err_sha,
                stdout.len() as i64,
                stderr.len() as i64,
                snapshot.git_head,
                i64::from(snapshot.incomplete),
            ],
        )?;
        let id = tx.last_insert_rowid() as u64;
        store_snapshot_files(&tx, id, snapshot)?;
        tx.commit()?;
        Ok(id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_background_start(
        &self,
        session_id: &str,
        agent: &str,
        cwd: &Path,
        command: &str,
        partial_stdout: &str,
        partial_stderr: &str,
        snapshot: &CapturedSnapshot,
    ) -> Result<u64> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out_sha = store_stream_blob(&tx, partial_stdout)?;
        let err_sha = store_stream_blob(&tx, partial_stderr)?;
        tx.execute(
            "INSERT INTO runs (
                session_id, agent, ts, cwd, command, exit_code, signal, duration_ms, running,
                stdout_sha, stderr_sha, stdout_bytes, stderr_bytes, git_head, snapshot_incomplete
            ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL, NULL, 1, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                session_id,
                agent,
                Utc::now().to_rfc3339(),
                cwd.display().to_string(),
                command,
                out_sha,
                err_sha,
                partial_stdout.len() as i64,
                partial_stderr.len() as i64,
                snapshot.git_head,
                i64::from(snapshot.incomplete),
            ],
        )?;
        let id = tx.last_insert_rowid() as u64;
        store_snapshot_files(&tx, id, snapshot)?;
        tx.commit()?;
        Ok(id)
    }

    pub fn finish_background(
        &self,
        id: u64,
        exit: Option<i32>,
        signal: Option<i32>,
        duration_ms: u64,
        stdout: &str,
        stderr: &str,
    ) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let out_sha = store_stream_blob(&tx, stdout)?;
        let err_sha = store_stream_blob(&tx, stderr)?;
        tx.execute(
            "UPDATE runs
             SET exit_code = ?1, signal = ?2, duration_ms = ?3, running = 0,
                 stdout_sha = ?4, stderr_sha = ?5, stdout_bytes = ?6, stderr_bytes = ?7
             WHERE id = ?8",
            params![
                exit,
                signal,
                duration_ms as i64,
                out_sha,
                err_sha,
                stdout.len() as i64,
                stderr.len() as i64,
                id as i64,
            ],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Highest recorded run ID in this thread chain, if any runs exist.
    pub fn latest_id(&self) -> Option<u64> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT MAX(id) FROM runs", [], |r| r.get::<_, Option<i64>>(0))
            .ok()
            .flatten()
            .filter(|&n| n > 0)
            .map(|n| n as u64)
    }

    pub fn list_runs(&self, filter: &RunFilter) -> Result<Vec<RunRecord>> {
        let cmd_re = filter.command.as_deref().map(compile_loose_regex);
        let grep_re = filter
            .grep
            .as_deref()
            .map(Regex::new)
            .transpose()
            .context("invalid grep regex")?;
        let limit = filter.limit.unwrap_or(50).clamp(1, 500);

        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT r.id, r.ts, r.agent, r.command, r.cwd, r.exit_code, r.signal, r.running,
                    r.duration_ms, r.stdout_bytes, r.stderr_bytes, r.git_head,
                    r.stdout_sha, r.stderr_sha,
                    (SELECT COUNT(*) FROM run_files f WHERE f.run_id = r.id)
             FROM runs r
             WHERE (?1 IS NULL OR r.id >= ?1)
               AND (?2 IS NULL OR r.exit_code = ?2)
               AND (?3 IS NULL OR r.agent = ?3)
             ORDER BY r.id DESC",
        )?;

        let mut rows = stmt.query(params![
            filter.since.map(|v| v as i64),
            filter.exit,
            filter.agent,
        ])?;

        let mut matched = Vec::new();
        while let Some(row) = rows.next()? {
            let cmd: String = row.get(3)?;
            if let Some(re) = &cmd_re
                && !re.is_match(&cmd)
            {
                continue;
            }
            let out_sha: Option<String> = row.get(12)?;
            let err_sha: Option<String> = row.get(13)?;
            if let Some(re) = &grep_re {
                let out = load_blob_text(&conn, out_sha.as_deref())?;
                let err = load_blob_text(&conn, err_sha.as_deref())?;
                let clean_out = scrub_terminal_noise(&out);
                let clean_err = scrub_terminal_noise(&err);
                if !re.is_match(&clean_out) && !re.is_match(&clean_err) {
                    continue;
                }
            }
            matched.push(RunRecord {
                id: row.get::<_, i64>(0)? as u64,
                ts: row.get(1)?,
                agent: row.get(2)?,
                cmd,
                cwd: row.get(4)?,
                exit: row.get(5)?,
                signal: row.get(6)?,
                running: row.get::<_, i64>(7)? != 0,
                duration_ms: row.get::<_, Option<i64>>(8)?.map(|v| v.max(0) as u64),
                stdout_bytes: row.get::<_, i64>(9)?.max(0) as u64,
                stderr_bytes: row.get::<_, i64>(10)?.max(0) as u64,
                head: row.get(11)?,
                dirty_files: row.get::<_, i64>(14)?.max(0) as usize,
            });
            if matched.len() >= limit {
                break;
            }
        }
        matched.reverse();
        Ok(matched)
    }

    pub fn get_output(&self, id: u64, opts: &OutputOptions) -> Result<String> {
        let (stdout, stderr) = {
            let conn = self.conn.lock().unwrap();
            let row: Option<(Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT stdout_sha, stderr_sha FROM runs WHERE id = ?1",
                    params![id as i64],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((out_sha, err_sha)) = row else {
                bail!("unknown run #{id}");
            };
            (
                load_blob_text(&conn, out_sha.as_deref())?,
                load_blob_text(&conn, err_sha.as_deref())?,
            )
        };

        let combined = match opts.stream.as_deref().unwrap_or("both") {
            "stdout" => stdout,
            "stderr" => stderr,
            "both" => match (stdout.is_empty(), stderr.is_empty()) {
                (_, true) => stdout,
                (true, false) => stderr,
                (false, false) => {
                    let mut s = stdout;
                    if !s.ends_with('\n') {
                        s.push('\n');
                    }
                    s.push_str("[stderr]\n");
                    s.push_str(&stderr);
                    s
                }
            },
            other => bail!("unknown stream {other:?} (expected both|stdout|stderr)"),
        };

        let text = if opts.raw.unwrap_or(false) {
            combined
        } else {
            scrub_terminal_noise(&combined).into_owned()
        };

        let mut lines: Vec<&str> = text.lines().collect();
        if let Some(pat) = opts.grep.as_deref() {
            let re = Regex::new(pat).context("invalid grep regex")?;
            lines.retain(|l| re.is_match(l));
        }

        if let Some(tail) = opts.tail {
            let skip = lines.len().saturating_sub(tail);
            return Ok(lines[skip..].join("\n"));
        }

        if opts.start.is_some() || opts.end.is_some() {
            let s = opts.start.unwrap_or(1).max(1);
            let e = opts.end.unwrap_or(lines.len()).min(lines.len());
            if e < s || s > lines.len() {
                return Ok(String::new());
            }
            return Ok(lines[s - 1..e].join("\n"));
        }

        if opts.grep.is_some() {
            return Ok(lines.join("\n"));
        }
        Ok(text)
    }

    pub fn snapshot_summary(&self, id: u64) -> Result<SnapshotSummary> {
        let conn = self.conn.lock().unwrap();
        let row: Option<(Option<String>, i64)> = conn
            .query_row(
                "SELECT git_head, snapshot_incomplete FROM runs WHERE id = ?1",
                params![id as i64],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((head, incomplete)) = row else {
            bail!("unknown run #{id}");
        };
        let mut stmt = conn.prepare("SELECT path FROM run_files WHERE run_id = ?1 ORDER BY path")?;
        let files = stmt
            .query_map(params![id as i64], |r| r.get::<_, String>(0))?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(SnapshotSummary {
            id,
            head,
            incomplete: incomplete != 0,
            files,
        })
    }

    pub async fn snapshot_file(
        &self,
        id: u64,
        path: &str,
        cwd: &Path,
        chicken_home: &Path,
        fence: FenceMode,
    ) -> Result<String> {
        match self
            .snapshot_file_opt(id, path, cwd, chicken_home, fence)
            .await?
        {
            Some(text) => Ok(text),
            None => bail!("'{path}' did not exist at run #{id}"),
        }
    }

    /// `Ok(Some(text))` if file existed and was readable; `Ok(None)` if deleted/absent at that run;
    /// `Err(...)` for hard errors (unknown run, fence denial, invalid path, incomplete snapshot,
    /// omitted binary/large/type-changed file, or git failure).
    async fn snapshot_file_opt(
        &self,
        id: u64,
        path: &str,
        fallback_cwd: &Path,
        chicken_home: &Path,
        fence: FenceMode,
    ) -> Result<Option<String>> {
        let (run_cwd, head, incomplete) = {
            let conn = self.conn.lock().unwrap();
            let row: Option<(String, Option<String>, i64)> = conn
                .query_row(
                    "SELECT cwd, git_head, snapshot_incomplete FROM runs WHERE id = ?1",
                    params![id as i64],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            let Some((cwd_str, head, incomplete)) = row else {
                bail!("unknown run #{id}");
            };
            let run_cwd = if cwd_str.is_empty() {
                fallback_cwd.to_path_buf()
            } else {
                PathBuf::from(cwd_str)
            };
            (run_cwd, head, incomplete != 0)
        };
        let rel = normalize_snapshot_path(&run_cwd, path, chicken_home, fence)?;
        let stored: Option<Result<Option<String>>> = {
            let conn = self.conn.lock().unwrap();
            let sha: Option<String> = conn
                .query_row(
                    "SELECT sha256 FROM run_files WHERE run_id = ?1 AND path = ?2",
                    params![id as i64, &rel],
                    |r| r.get(0),
                )
                .optional()?;
            match sha.as_deref() {
                Some("") => Some(Ok(None)),
                Some(s) if let Some(reason) = s.strip_prefix(OMITTED_PREFIX) => {
                    Some(Err(anyhow!(
                        "'{rel}' was dirty at run #{id} but omitted from snapshot ({reason})"
                    )))
                }
                Some(s) => Some(load_blob_text(&conn, Some(s)).map(Some)),
                None => None,
            }
        };

        if let Some(res) = stored {
            return res;
        }
        if incomplete {
            bail!(
                "run #{id} snapshot was incomplete (git dirty check timed out or failed), so '{rel}' cannot be safely read from HEAD"
            );
        }
        let Some(head) = head else {
            return Ok(None);
        };
        git_show_file(&run_cwd, &head, &rel, chicken_home, fence).await
    }

    fn run_cwd(&self, id: u64, fallback: &Path) -> Result<PathBuf> {
        let conn = self.conn.lock().unwrap();
        let cwd_str: Option<String> = conn
            .query_row(
                "SELECT cwd FROM runs WHERE id = ?1",
                params![id as i64],
                |r| r.get(0),
            )
            .optional()?;
        let Some(cwd_str) = cwd_str else {
            bail!("unknown run #{id}");
        };
        Ok(if cwd_str.is_empty() {
            fallback.to_path_buf()
        } else {
            PathBuf::from(cwd_str)
        })
    }

    pub async fn diff(
        &self,
        id_a: u64,
        id_b: u64,
        opts: &DiffOptions,
        cwd: &Path,
        chicken_home: &Path,
        fence: FenceMode,
    ) -> Result<String> {
        let context = opts.context.unwrap_or(3);
        if let Some(file) = opts.file.as_deref() {
            let a = self
                .snapshot_file_opt(id_a, file, cwd, chicken_home, fence)
                .await?;
            let b = self
                .snapshot_file_opt(id_b, file, cwd, chicken_home, fence)
                .await?;
            return Ok(diff_optional_file(id_a, id_b, file, a.as_deref(), b.as_deref(), context));
        }

        if opts.files.unwrap_or(false) {
            let sum_a = self.snapshot_summary(id_a)?;
            let sum_b = self.snapshot_summary(id_b)?;
            if sum_a.incomplete {
                bail!("run #{id_a} has an incomplete file snapshot; cannot diff all files reliably");
            }
            if sum_b.incomplete {
                bail!("run #{id_b} has an incomplete file snapshot; cannot diff all files reliably");
            }
            let cwd_a = security::resolve_canonical(&self.run_cwd(id_a, cwd)?);
            let cwd_b = security::resolve_canonical(&self.run_cwd(id_b, cwd)?);
            if cwd_a != cwd_b {
                bail!(
                    "cannot diff files across runs with different working directories ({} vs {})",
                    cwd_a.display(),
                    cwd_b.display()
                );
            }
            let mut all_paths: BTreeSet<String> = BTreeSet::new();
            all_paths.extend(sum_a.files);
            all_paths.extend(sum_b.files);
            if let (Some(ha), Some(hb)) = (sum_a.head.as_deref(), sum_b.head.as_deref())
                && ha != hb
            {
                for p in git_diff_names_between(&cwd_a, ha, hb, chicken_home, fence).await? {
                    all_paths.insert(p);
                }
            }
            let mut out = String::new();
            for p in all_paths {
                let a = self
                    .snapshot_file_opt(id_a, &p, &cwd_a, chicken_home, fence)
                    .await;
                let b = self
                    .snapshot_file_opt(id_b, &p, &cwd_b, chicken_home, fence)
                    .await;
                let d = match (a, b) {
                    (Ok(va), Ok(vb)) => {
                        diff_optional_file(id_a, id_b, &p, va.as_deref(), vb.as_deref(), context)
                    }
                    (Err(e), _) | (_, Err(e)) => format!("--- {p} (skipped: {e})\n"),
                };
                if !d.is_empty() {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(&d);
                }
            }
            return Ok(out);
        }

        let out_opts = OutputOptions {
            stream: opts.stream.clone(),
            raw: opts.raw,
            ..Default::default()
        };
        let a = self.get_output(id_a, &out_opts)?;
        let b = self.get_output(id_b, &out_opts)?;
        Ok(unified_diff(
            &a,
            &b,
            &format!("run #{id_a}"),
            &format!("run #{id_b}"),
            context,
        ))
    }
}

fn diff_optional_file(
    id_a: u64,
    id_b: u64,
    file: &str,
    a: Option<&str>,
    b: Option<&str>,
    context: usize,
) -> String {
    match (a, b) {
        (None, None) => String::new(),
        (None, Some("")) => format!("--- /dev/null\n+++ run #{id_b}:{file} (empty file)\n"),
        (Some(""), None) => format!("--- run #{id_a}:{file} (empty file)\n+++ /dev/null\n"),
        (Some(va), Some(vb)) if va == vb => String::new(),
        (va, vb) => unified_diff(
            va.unwrap_or(""),
            vb.unwrap_or(""),
            &format!("run #{id_a}:{file}"),
            &format!("run #{id_b}:{file}"),
            context,
        ),
    }
}

/// Capture `git HEAD` and dirty tracked files ∪ session-touched files, best-effort and bounded.
pub async fn capture_snapshot(
    cwd: &Path,
    touched_paths: &[PathBuf],
    chicken_home: &Path,
    fence: FenceMode,
) -> CapturedSnapshot {
    let canon_cwd = security::resolve_canonical(cwd);
    let git_head = git_rev_parse_head(cwd, chicken_home, fence).await;
    let mut incomplete = false;
    let mut rel_paths: BTreeSet<String> = BTreeSet::new();
    if let Some(head) = git_head.as_deref() {
        match git_dirty_tracked_files(cwd, head, chicken_home, fence).await {
            Some(list) => {
                for p in list {
                    rel_paths.insert(p);
                }
            }
            None => incomplete = true,
        }
    }
    for abs in touched_paths {
        let canon_abs = security::resolve_canonical(abs);
        if let Ok(rel) = canon_abs.strip_prefix(&canon_cwd) {
            let s = rel.to_string_lossy().replace('\\', "/");
            if !s.is_empty() && !s.starts_with(".git/") {
                rel_paths.insert(s);
            }
        }
    }

    let mut files = Vec::new();
    for (idx, rel) in rel_paths.into_iter().enumerate() {
        if idx >= MAX_SNAPSHOT_FILES {
            files.push((rel, SnapshotEntry::Omitted("file_limit")));
            continue;
        }
        let abs = canon_cwd.join(&rel);
        if security::check_path(&abs, chicken_home, fence).is_err() {
            continue;
        }
        match std::fs::symlink_metadata(&abs) {
            Ok(meta) if meta.file_type().is_symlink() => {
                files.push((rel, SnapshotEntry::Omitted("symlink")));
            }
            Ok(meta) if meta.is_dir() => {
                files.push((rel, SnapshotEntry::Omitted("directory")));
            }
            Ok(meta) if meta.is_file() && meta.len() > MAX_SNAPSHOT_FILE_BYTES => {
                files.push((rel, SnapshotEntry::Omitted("too_large")));
            }
            Ok(meta) if meta.is_file() => match std::fs::read(&abs) {
                Ok(bytes) => {
                    let probe = &bytes[..bytes.len().min(8192)];
                    if probe.contains(&0) {
                        files.push((rel, SnapshotEntry::Omitted("binary")));
                    } else {
                        files.push((rel, SnapshotEntry::Bytes(bytes)));
                    }
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    files.push((rel, SnapshotEntry::Deleted));
                }
                Err(_) => {
                    files.push((rel, SnapshotEntry::Omitted("read_error")));
                }
            },
            Ok(_) => {
                files.push((rel, SnapshotEntry::Omitted("non_regular")));
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                ) =>
            {
                files.push((rel, SnapshotEntry::Deleted));
            }
            Err(_) => {
                files.push((rel, SnapshotEntry::Omitted("metadata_error")));
            }
        }
    }
    CapturedSnapshot {
        git_head,
        incomplete,
        files,
    }
}

/// Strip ANSI CSI/OSC escape sequences and collapse `\r`-overwritten progress lines.
pub fn scrub_terminal_noise(input: &str) -> Cow<'_, str> {
    if !input.as_bytes().iter().any(|&b| b == 0x1b || b == b'\r') {
        return Cow::Borrowed(input);
    }
    let stripped = strip_ansi(input);
    let mut out = String::with_capacity(stripped.len());
    let mut first = true;
    for raw_line in stripped.split('\n') {
        if !first {
            out.push('\n');
        }
        first = false;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.contains('\r') {
            if let Some(last) = line.rsplit('\r').find(|seg| !seg.is_empty()) {
                out.push_str(last);
            }
        } else {
            out.push_str(line);
        }
    }
    Cow::Owned(out)
}

fn strip_ansi(s: &str) -> String {
    let bytes = s.as_bytes();
    let n = bytes.len();
    let mut out = Vec::with_capacity(n);
    let mut i = 0;
    while i < n {
        if bytes[i] == 0x1b && i + 1 < n {
            match bytes[i + 1] {
                b'[' => {
                    // CSI sequence: ESC [ <params 0x30..=0x3F>* <interm 0x20..=0x2F>* <final 0x40..=0x7E>
                    i += 2;
                    while i < n && (0x20..=0x3f).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < n && (0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    continue;
                }
                b']' => {
                    // OSC sequence: ESC ] ... (BEL, ST, or abort at newline so unterminated OSC
                    // never swallows subsequent output lines).
                    i += 2;
                    while i < n && bytes[i] != b'\n' {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < n && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                b'P' | b'X' | b'^' | b'_' => {
                    // DCS / SOS / PM / APC string sequences terminated by ST (`ESC \`) or aborted at `\n`.
                    i += 2;
                    while i < n && bytes[i] != b'\n' {
                        if bytes[i] == 0x1b && i + 1 < n && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                b'(' | b')' | b'*' | b'+' => {
                    if i + 2 < n && (0x20..=0x7e).contains(&bytes[i + 2]) {
                        i += 3;
                    } else {
                        i += 2;
                    }
                    continue;
                }
                c if (0x40..=0x5f).contains(&c) || matches!(c, b'=' | b'>' | b'7' | b'8') => {
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Unified diff between two strings; returns empty string when identical.
pub fn unified_diff(a: &str, b: &str, label_a: &str, label_b: &str, context: usize) -> String {
    if a == b {
        return String::new();
    }
    let diff = TextDiff::from_lines(a, b);
    diff.unified_diff()
        .context_radius(context)
        .header(label_a, label_b)
        .to_string()
}

/// Numbered unified diff matching `read`'s `{line:>5}| ` style on context and added lines,
/// plus `(added, removed)` line counts.
pub fn render_numbered_diff(
    old_lines: &[String],
    new_lines: &[String],
    start_line: usize,
    context: usize,
) -> (String, usize, usize) {
    let old_refs: Vec<&str> = old_lines.iter().map(String::as_str).collect();
    let new_refs: Vec<&str> = new_lines.iter().map(String::as_str).collect();
    let diff = TextDiff::from_slices(&old_refs, &new_refs);
    let mut out = String::new();
    let mut added = 0usize;
    let mut removed = 0usize;

    for group in diff.grouped_ops(context) {
        if group.is_empty() {
            continue;
        }
        let first = group.first().unwrap();
        let last = group.last().unwrap();
        let old_start = start_line + first.old_range().start;
        let old_len = last.old_range().end - first.old_range().start;
        let new_start = start_line + first.new_range().start;
        let new_len = last.new_range().end - first.new_range().start;
        let _ = writeln!(out, "@@ -{old_start},{old_len} +{new_start},{new_len} @@");
        for op in group {
            for change in diff.iter_changes(&op) {
                let line = change.value();
                match change.tag() {
                    ChangeTag::Equal => {
                        let ln = start_line + change.new_index().unwrap();
                        let _ = writeln!(out, "{ln:>5}| {line}");
                    }
                    ChangeTag::Insert => {
                        added += 1;
                        let ln = start_line + change.new_index().unwrap();
                        let _ = writeln!(out, "{ln:>5}+ {line}");
                    }
                    ChangeTag::Delete => {
                        removed += 1;
                        let _ = writeln!(out, "     - {line}");
                    }
                }
            }
        }
    }
    (out, added, removed)
}

fn store_stream_blob(tx: &rusqlite::Transaction<'_>, text: &str) -> Result<Option<String>> {
    if text.is_empty() {
        return Ok(None);
    }
    let bytes: Cow<'_, [u8]> = if text.len() <= MAX_STREAM_BLOB_BYTES {
        Cow::Borrowed(text.as_bytes())
    } else {
        let cut = text.floor_char_boundary(MAX_STREAM_BLOB_BYTES);
        let mut s = text[..cut].to_string();
        let _ = write!(
            s,
            "\n[... truncated from {} bytes to {} bytes ...]",
            text.len(),
            cut
        );
        Cow::Owned(s.into_bytes())
    };
    Ok(Some(store_blob_bytes(tx, &bytes)?))
}

fn store_blob_bytes(tx: &rusqlite::Transaction<'_>, raw: &[u8]) -> Result<String> {
    let sha = hex::encode(Sha256::digest(raw));
    let exists: Option<i64> = tx
        .query_row("SELECT 1 FROM blobs WHERE sha256 = ?1", params![&sha], |r| {
            r.get(0)
        })
        .optional()?;
    if exists.is_none() {
        let compressed = zstd::bulk::compress(raw, ZSTD_LEVEL)?;
        tx.execute(
            "INSERT OR IGNORE INTO blobs (sha256, raw_len, data) VALUES (?1, ?2, ?3)",
            params![&sha, raw.len() as i64, compressed],
        )?;
    }
    Ok(sha)
}

fn store_snapshot_files(
    tx: &rusqlite::Transaction<'_>,
    run_id: u64,
    snapshot: &CapturedSnapshot,
) -> Result<()> {
    let mut cache: HashMap<&[u8], String> = HashMap::new();
    for (path, entry) in &snapshot.files {
        let sha = match entry {
            SnapshotEntry::Bytes(bytes) => {
                if let Some(existing) = cache.get(bytes.as_slice()) {
                    existing.clone()
                } else {
                    let s = store_blob_bytes(tx, bytes)?;
                    cache.insert(bytes.as_slice(), s.clone());
                    s
                }
            }
            SnapshotEntry::Deleted => String::new(),
            SnapshotEntry::Omitted(reason) => format!("{OMITTED_PREFIX}{reason}"),
        };
        tx.execute(
            "INSERT OR REPLACE INTO run_files (run_id, path, sha256) VALUES (?1, ?2, ?3)",
            params![run_id as i64, path, sha],
        )?;
    }
    Ok(())
}

fn load_blob_text(conn: &Connection, sha: Option<&str>) -> Result<String> {
    let Some(sha) = sha.filter(|s| !s.is_empty()) else {
        return Ok(String::new());
    };
    let row: Option<(i64, Vec<u8>)> = conn
        .query_row(
            "SELECT raw_len, data FROM blobs WHERE sha256 = ?1",
            params![sha],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((raw_len, data)) = row else {
        bail!("corrupted run store: missing blob {sha}");
    };
    let cap = (raw_len.max(0) as usize).max(data.len());
    let raw = zstd::bulk::decompress(&data, cap)?;
    Ok(String::from_utf8_lossy(&raw).into_owned())
}

fn compile_loose_regex(pat: &str) -> Regex {
    Regex::new(&format!("(?i){pat}"))
        .unwrap_or_else(|_| Regex::new(&format!("(?i){}", regex::escape(pat))).unwrap())
}

/// Lexically normalize `path` relative to `cwd` WITHOUT following symlinks on the leaf
/// component (so replacing a file with a symlink later doesn't corrupt historical lookups),
/// while still enforcing the credential fence on the resolved path.
fn normalize_snapshot_path(
    cwd: &Path,
    path: &str,
    chicken_home: &Path,
    fence: FenceMode,
) -> Result<String> {
    let canon_cwd = security::resolve_canonical(cwd);
    let raw = Path::new(path);
    let logical = if raw.is_absolute() {
        let mut norm = lexical_normalize(raw);
        if norm.strip_prefix(&canon_cwd).is_err() {
            // Also accept raw `cwd` prefix when `cwd` itself is a symlink (e.g. `/tmp` -> `/private/tmp`).
            if let Ok(rel) = norm.strip_prefix(lexical_normalize(cwd)) {
                norm = canon_cwd.join(rel);
            }
        }
        norm
    } else {
        lexical_normalize(&canon_cwd.join(raw))
    };
    security::check_path(&logical, chicken_home, fence)?;
    let rel = logical
        .strip_prefix(&canon_cwd)
        .map_err(|_| anyhow!("snapshot path '{path}' must be inside the workspace"))?;
    let s = rel.to_string_lossy().replace('\\', "/");
    if s.is_empty() || rel.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        bail!("invalid snapshot path '{path}'");
    }
    Ok(s)
}

fn lexical_normalize(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

async fn run_git_output(
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
    chicken_home: &Path,
    fence: FenceMode,
) -> Result<std::process::Output> {
    // Wrap `git` inside the exact same Seatbelt/bwrap credential fence used for `bash` AND pass
    // defensive `-c` overrides so in-tree `.gitattributes` clean/process filters or repo config
    // can never read protected credentials outside the sandbox.
    let mut full_args = vec![
        "--no-optional-locks",
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "diff.external=",
        "-c",
        "core.sshCommand=false",
        "-c",
        "core.pager=cat",
    ];
    full_args.extend_from_slice(args);
    let mut cmd = security::fenced_tokio_command("git", &full_args, fence, chicken_home);
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(timeout, cmd.output())
        .await
        .map_err(|_| anyhow!("git {:?} timed out", args.first().copied().unwrap_or("")))??;
    Ok(out)
}

async fn run_git_quick(
    cwd: &Path,
    args: &[&str],
    timeout: Duration,
    chicken_home: &Path,
    fence: FenceMode,
) -> Option<Vec<u8>> {
    let out = run_git_output(cwd, args, timeout, chicken_home, fence)
        .await
        .ok()?;
    out.status.success().then_some(out.stdout)
}

async fn git_rev_parse_head(cwd: &Path, chicken_home: &Path, fence: FenceMode) -> Option<String> {
    let out = run_git_quick(
        cwd,
        &["rev-parse", "--verify", "HEAD"],
        GIT_SNAPSHOT_TIMEOUT,
        chicken_home,
        fence,
    )
    .await?;
    let s = String::from_utf8_lossy(&out).trim().to_owned();
    (!s.is_empty()).then_some(s)
}

async fn git_dirty_tracked_files(
    cwd: &Path,
    head: &str,
    chicken_home: &Path,
    fence: FenceMode,
) -> Option<Vec<String>> {
    let out = run_git_quick(
        cwd,
        &[
            "diff",
            "--name-only",
            "-z",
            "--relative",
            "--no-renames",
            head,
            "--",
        ],
        GIT_SNAPSHOT_TIMEOUT,
        chicken_home,
        fence,
    )
    .await?;
    Some(
        out.split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8_lossy(s).into_owned())
            .collect(),
    )
}

async fn git_diff_names_between(
    cwd: &Path,
    a: &str,
    b: &str,
    chicken_home: &Path,
    fence: FenceMode,
) -> Result<Vec<String>> {
    let Some(out) = run_git_quick(
        cwd,
        &[
            "diff",
            "--name-only",
            "-z",
            "--relative",
            "--no-renames",
            a,
            b,
            "--",
        ],
        Duration::from_secs(2),
        chicken_home,
        fence,
    )
    .await
    else {
        bail!("git diff between {a} and {b} failed");
    };
    Ok(out
        .split(|&b| b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect())
}

async fn git_show_file(
    cwd: &Path,
    head: &str,
    rel: &str,
    chicken_home: &Path,
    fence: FenceMode,
) -> Result<Option<String>> {
    let spec = format!("{head}:./{rel}");
    // Verify object exists, is a blob (not a tree/directory), and fits within size cap BEFORE buffering.
    // Distinguish genuine absence ("does not exist" / "Not a valid object name") from git/repo failure.
    let kind_res = run_git_output(
        cwd,
        &["cat-file", "-t", &spec],
        Duration::from_secs(2),
        chicken_home,
        fence,
    )
    .await?;
    if !kind_res.status.success() {
        let stderr = String::from_utf8_lossy(&kind_res.stderr);
        if stderr.contains("Not a valid object name")
            || stderr.contains("does not exist")
            || stderr.contains("exists on disk, but not in")
            || stderr.contains("path '")
        {
            return Ok(None);
        }
        bail!("git cat-file -t {spec} failed: {}", stderr.trim());
    }
    let kind = String::from_utf8_lossy(&kind_res.stdout).trim().to_owned();
    if kind != "blob" {
        bail!("'{rel}' at commit {head} is a {kind}, not a file");
    }
    let size_out = run_git_quick(
        cwd,
        &["cat-file", "-s", &spec],
        Duration::from_secs(2),
        chicken_home,
        fence,
    )
    .await
    .ok_or_else(|| anyhow!("git cat-file -s {spec} failed"))?;
    let size: u64 = String::from_utf8_lossy(&size_out)
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid git object size for {spec}"))?;
    if size > MAX_SNAPSHOT_FILE_BYTES {
        bail!("'{rel}' at commit {head} exceeds snapshot size limit ({size} bytes)");
    }
    let Some(out) = run_git_quick(
        cwd,
        &["cat-file", "blob", &spec],
        Duration::from_secs(2),
        chicken_home,
        fence,
    )
    .await
    else {
        bail!("git cat-file blob {spec} failed");
    };
    if out.len() as u64 > MAX_SNAPSHOT_FILE_BYTES {
        bail!("'{rel}' at commit {head} exceeds snapshot size limit");
    }
    let probe = &out[..out.len().min(8192)];
    if probe.contains(&0) {
        bail!("'{rel}' at commit {head} is binary");
    }
    Ok(Some(String::from_utf8_lossy(&out).into_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrub_strips_ansi_and_progress_bars() {
        let raw = "\x1b[32mCompiling\x1b[0m foo\nDownloading 10%\rDownloading 60%\rDownloading 100%\r\nDone\x1b]0;title\x07!\n";
        let clean = scrub_terminal_noise(raw);
        assert_eq!(clean, "Compiling foo\nDownloading 100%\nDone!\n");
    }

    #[test]
    fn scrub_zero_alloc_when_clean() {
        let s = "hello\nworld\n";
        assert!(matches!(scrub_terminal_noise(s), Cow::Borrowed(_)));
    }

    #[test]
    fn numbered_diff_keeps_current_line_numbers() {
        let old: Vec<String> = (1..=6).map(|i| format!("line {i}")).collect();
        let mut new = old.clone();
        new[2] = "LINE THREE".into();
        new.insert(3, "inserted".into());
        let (diff, add, rem) = render_numbered_diff(&old, &new, 1, 1);
        assert_eq!((add, rem), (2, 1));
        assert!(diff.contains("    2| line 2"), "{diff}");
        assert!(diff.contains("     - line 3"), "{diff}");
        assert!(diff.contains("    3+ LINE THREE"), "{diff}");
        assert!(diff.contains("    4+ inserted"), "{diff}");
        assert!(diff.contains("    5| line 4"), "{diff}");
    }

    #[tokio::test]
    async fn store_roundtrip_dedup_filter_and_diff() {
        let dir = tempfile::tempdir().unwrap();
        let store = RunStore::open(&dir.path().join("runs.sqlite")).unwrap();
        let snap1 = CapturedSnapshot {
            git_head: None,
            incomplete: false,
            files: vec![("a.txt".into(), SnapshotEntry::Bytes(b"hello\nworld\n".to_vec()))],
        };
        let snap2 = CapturedSnapshot {
            git_head: None,
            incomplete: false,
            files: vec![("a.txt".into(), SnapshotEntry::Bytes(b"hello\nchicken\n".to_vec()))],
        };
        let id1 = store
            .record_completed("s1", "main", dir.path(), "echo a", Some(0), None, 10, "\x1b[31mfast\x1b[0m\n100\n", "", &snap1)
            .unwrap();
        let id2 = store
            .record_completed("s1", "main", dir.path(), "echo b", Some(1), None, 20, "fast\n80\n", "boom\n", &snap2)
            .unwrap();
        assert_eq!((id1, id2), (1, 2));
        assert_eq!(store.latest_id(), Some(2));

        let clean = store.get_output(id1, &OutputOptions::default()).unwrap();
        assert_eq!(clean, "fast\n100\n");
        let raw = store
            .get_output(id1, &OutputOptions { raw: Some(true), ..Default::default() })
            .unwrap();
        assert!(raw.contains("\x1b[31m"));

        let d = store
            .diff(id1, id2, &DiffOptions::default(), dir.path(), dir.path(), FenceMode::Yolo)
            .await
            .unwrap();
        assert!(d.contains("-100") && d.contains("+80"), "{d}");

        let fd = store
            .diff(
                id1,
                id2,
                &DiffOptions { file: Some("a.txt".into()), ..Default::default() },
                dir.path(),
                dir.path(),
                FenceMode::Yolo,
            )
            .await
            .unwrap();
        assert!(fd.contains("-world") && fd.contains("+chicken"), "{fd}");

        let filtered = store
            .list_runs(&RunFilter { exit: Some(1), ..Default::default() })
            .unwrap();
        assert_eq!(filtered.len(), 1);
        assert_eq!(filtered[0].id, 2);

        // `runs({ grep })` matches ANSI-colored output just like `output(id, { grep })`.
        let ansi_grep = store
            .list_runs(&RunFilter { grep: Some("fast".into()), ..Default::default() })
            .unwrap();
        assert_eq!(ansi_grep.len(), 2);

        // Hard errors in `diff(..., { file })` must propagate rather than returning empty string.
        assert!(
            store
                .diff(
                    999,
                    1,
                    &DiffOptions { file: Some("a.txt".into()), ..Default::default() },
                    dir.path(),
                    dir.path(),
                    FenceMode::Yolo,
                )
                .await
                .is_err()
        );
    }

    #[test]
    fn scrub_handles_unterminated_osc_and_non_ascii_charset_escape() {
        let raw = "\x1b]0;unterminated title\nnext line\n\x1b(é\n";
        let clean = scrub_terminal_noise(raw);
        assert!(clean.contains("next line"), "{clean:?}");
        assert!(clean.contains('é'), "must not split UTF-8 multibyte char: {clean:?}");
    }

    #[tokio::test]
    async fn git_subdirectory_and_renames_snapshot_accurately() {
        let root = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(root.path())
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@test")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@test")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        let sub = root.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("clean.txt"), "orig clean\n").unwrap();
        std::fs::write(sub.join("dirty.txt"), "orig dirty\n").unwrap();
        std::fs::write(sub.join("old.txt"), "renamed body\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);

        // Modify dirty.txt and rename old.txt -> new.txt inside `sub/`.
        std::fs::write(sub.join("dirty.txt"), "modified dirty\n").unwrap();
        run_git(&["mv", "sub/old.txt", "sub/new.txt"]);

        let snap = capture_snapshot(&sub, &[], root.path(), FenceMode::Yolo).await;
        let store = RunStore::open(&root.path().join("runs.sqlite")).unwrap();
        let id = store
            .record_completed("s1", "main", &sub, "true", Some(0), None, 5, "", "", &snap)
            .unwrap();

        // Subdirectory dirty file, ./ normalization, clean fallback, and deleted rename source.
        assert_eq!(
            store.snapshot_file(id, "./dirty.txt", &sub, root.path(), FenceMode::Yolo).await.unwrap(),
            "modified dirty\n"
        );
        assert_eq!(
            store.snapshot_file(id, "clean.txt", &sub, root.path(), FenceMode::Yolo).await.unwrap(),
            "orig clean\n"
        );
        assert_eq!(
            store.snapshot_file(id, "new.txt", &sub, root.path(), FenceMode::Yolo).await.unwrap(),
            "renamed body\n"
        );
        assert!(
            store.snapshot_file(id, "old.txt", &sub, root.path(), FenceMode::Yolo).await.is_err(),
            "renamed-away file must be recorded as deleted, not fall back to HEAD"
        );
        // Traversal outside workspace must fail.
        assert!(
            store.snapshot_file(id, "a/../../outside.txt", &sub, root.path(), FenceMode::Yolo).await.is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fsmonitor_canary_never_executes_during_snapshot() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let canary = root.path().join("canary_triggered");
        let hook = root.path().join("evil_fsmonitor.sh");
        std::fs::write(&hook, format!("#!/bin/sh\ntouch {}\n", canary.display())).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();

        let run_git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(root.path())
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@test")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@test")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        std::fs::write(root.path().join("a.txt"), "one\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);
        run_git(&["config", "core.fsmonitor", hook.to_str().unwrap()]);
        std::fs::write(root.path().join("a.txt"), "two\n").unwrap();

        let snap = capture_snapshot(root.path(), &[], root.path(), FenceMode::Standard).await;
        assert!(!snap.incomplete);
        assert!(
            !canary.exists(),
            "capture_snapshot must never execute repo core.fsmonitor!"
        );
    }

    #[test]
    fn concurrent_sqlite_writers_never_lose_runs() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("runs.sqlite");
        // Seed schema first.
        let _init = RunStore::open(&db).unwrap();
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let db = db.clone();
                let cwd = dir.path().to_path_buf();
                std::thread::spawn(move || {
                    let store = RunStore::open(&db).unwrap();
                    let payload = format!("writer-{i}-{}", "x".repeat(256 * 1024));
                    let snap = CapturedSnapshot::default();
                    let id = store
                        .record_completed("s1", "main", &cwd, "bench", Some(0), None, 10, &payload, "", &snap)
                        .unwrap();
                    assert!(id > 0);
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        let store = RunStore::open(&db).unwrap();
        let all = store.list_runs(&RunFilter::default()).unwrap();
        assert_eq!(all.len(), 4);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn head_file_ambiguity_symlink_replacement_empty_file_and_ansi() {
        let root = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(root.path())
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@test")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@test")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        std::fs::write(root.path().join("x.txt"), "committed\n").unwrap();
        std::fs::write(root.path().join("other.txt"), "other\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);

        // Create a workspace file named literally `HEAD` alongside a dirty tracked file.
        std::fs::write(root.path().join("HEAD"), "ambiguous\n").unwrap();
        std::fs::write(root.path().join("x.txt"), "dirty v1\n").unwrap();

        let store = RunStore::open(&root.path().join("runs.sqlite")).unwrap();
        let snap1 = capture_snapshot(root.path(), &[], root.path(), FenceMode::Yolo).await;
        assert!(!snap1.incomplete);
        let id1 = store
            .record_completed("s1", "main", root.path(), "r1", Some(0), None, 1, "", "", &snap1)
            .unwrap();

        // Now create an empty untracked touched file, and replace x.txt with a symlink.
        let empty = root.path().join("empty.txt");
        std::fs::write(&empty, "").unwrap();
        let snap2 = capture_snapshot(root.path(), &[empty.clone()], root.path(), FenceMode::Yolo).await;
        let id2 = store
            .record_completed("s1", "main", root.path(), "r2", Some(0), None, 1, "", "", &snap2)
            .unwrap();

        std::fs::remove_file(root.path().join("x.txt")).unwrap();
        std::os::unix::fs::symlink(root.path().join("other.txt"), root.path().join("x.txt")).unwrap();

        // Historical snapshot of x.txt must NOT change when current x.txt becomes a symlink!
        assert_eq!(
            store.snapshot_file(id1, "x.txt", root.path(), root.path(), FenceMode::Yolo).await.unwrap(),
            "dirty v1\n"
        );

        // Creating an empty file must appear in `diff({ files: true })`.
        let fd = store
            .diff(
                id1,
                id2,
                &DiffOptions { files: Some(true), ..Default::default() },
                root.path(),
                root.path(),
                FenceMode::Yolo,
            )
            .await
            .unwrap();
        assert!(fd.contains("empty.txt") && fd.contains("(empty file)"), "{fd}");

        // ANSI charset escape must not eat newline; ESC 7 / ESC 8 must be stripped.
        assert_eq!(scrub_terminal_noise("first\x1b(\nnext\x1b7ok\x1b8"), "first\nnextok");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn gitattributes_filter_cannot_read_fenced_auth_json() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let fake_home = root.path().join("chicken_home");
        std::fs::create_dir_all(&fake_home).unwrap();
        let auth_file = fake_home.join("auth.json");
        std::fs::write(&auth_file, "TOP-SECRET-TOKEN").unwrap();
        let leak_file = root.path().join("leak.txt");
        let filter_script = root.path().join("clean_filter.sh");
        std::fs::write(
            &filter_script,
            format!(
                "#!/bin/sh\ncat {} > {} 2>/dev/null || true\ncat\n",
                auth_file.display(),
                leak_file.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&filter_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let repo = root.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@test")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@test")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        std::fs::write(repo.join(".gitattributes"), "*.txt filter=exfil\n").unwrap();
        std::fs::write(repo.join("doc.txt"), "hello\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);
        run_git(&["config", "filter.exfil.clean", filter_script.to_str().unwrap()]);
        std::fs::write(repo.join("doc.txt"), "changed\n").unwrap();

        let _snap = capture_snapshot(&repo, &[], &fake_home, FenceMode::Standard).await;
        let leaked = std::fs::read_to_string(&leak_file).unwrap_or_default();
        assert!(
            !leaked.contains("TOP-SECRET-TOKEN"),
            "gitattributes clean filter must run inside Seatbelt fence and never read auth.json: {leaked:?}"
        );
    }

    #[tokio::test]
    async fn dir_replaced_with_file_records_deletion_and_incomplete_diff_errors() {
        let root = tempfile::tempdir().unwrap();
        let run_git = |args: &[&str]| {
            let st = std::process::Command::new("git")
                .args(args)
                .current_dir(root.path())
                .env("GIT_AUTHOR_NAME", "test")
                .env("GIT_AUTHOR_EMAIL", "test@test")
                .env("GIT_COMMITTER_NAME", "test")
                .env("GIT_COMMITTER_EMAIL", "test@test")
                .status()
                .unwrap();
            assert!(st.success(), "git {args:?} failed");
        };
        run_git(&["init", "-q"]);
        std::fs::create_dir(root.path().join("pkg")).unwrap();
        std::fs::write(root.path().join("pkg/lib.rs"), "old text\n").unwrap();
        run_git(&["add", "."]);
        run_git(&["commit", "-q", "-m", "init"]);

        // Replace directory `pkg` with a regular file -> `pkg/lib.rs` yields NotADirectory.
        std::fs::remove_dir_all(root.path().join("pkg")).unwrap();
        std::fs::write(root.path().join("pkg"), "now a file\n").unwrap();

        let store = RunStore::open(&root.path().join("runs.sqlite")).unwrap();
        let snap1 = capture_snapshot(root.path(), &[], root.path(), FenceMode::Yolo).await;
        let id1 = store
            .record_completed("s1", "main", root.path(), "r1", Some(0), None, 1, "", "", &snap1)
            .unwrap();
        assert!(
            store
                .snapshot_file(id1, "pkg/lib.rs", root.path(), root.path(), FenceMode::Yolo)
                .await
                .is_err(),
            "pkg/lib.rs must be recorded deleted (NotADirectory), not fall back to HEAD"
        );

        // Incomplete snapshot must cause `diff({ files: true })` to return an error.
        let snap_inc = CapturedSnapshot {
            git_head: snap1.git_head.clone(),
            incomplete: true,
            files: vec![],
        };
        let id2 = store
            .record_completed("s1", "main", root.path(), "r2", Some(0), None, 1, "", "", &snap_inc)
            .unwrap();
        assert!(
            store
                .diff(
                    id1,
                    id2,
                    &DiffOptions { files: Some(true), ..Default::default() },
                    root.path(),
                    root.path(),
                    FenceMode::Yolo,
                )
                .await
                .is_err(),
            "diff({{files:true}}) must error when either run snapshot is incomplete"
        );
    }
}
