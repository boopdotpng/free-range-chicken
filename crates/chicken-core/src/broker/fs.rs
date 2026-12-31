//! Filesystem tools: `read`, `write`, `edit` (patch), `show_image`, and path helpers.
use super::{ToolBroker, truncate_preview};
use crate::patch::{FileDelta, apply_patch_serialized, lock_paths, patch_paths};
use crate::profile;
use crate::runs::render_numbered_diff;
use crate::security;
use crate::types::{ActivityCategory, AgentEvent, ImageAttachment};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::atomic::Ordering;

/// Files at or below this line count always return full content on change instead of a diff.
const DIFF_MIN_LINES: usize = 40;
/// Only return an incremental diff if it is strictly smaller than this fraction of the full output.
const DIFF_MAX_PERCENT: usize = 60;

#[derive(Debug, Clone)]
pub struct ReadResult {
    pub text: String,
    pub image: Option<ImageAttachment>,
    pub was_duplicate: bool,
}

#[derive(Debug, Clone)]
pub(super) struct ReadSnapshot {
    sha256: [u8; 32],
    lines: Vec<String>,
    start: usize,
    end: usize,
    total: usize,
}


impl ToolBroker {
    pub async fn read_file(
        &self,
        path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
        raw: bool,
        force: bool,
        from_code_mode: bool,
    ) -> Result<ReadResult> {
        let abs = self.resolve_path(path);
        let display = rel_display(&self.cwd, &abs);
        let activity = self.emit_start(
            ActivityCategory::Read,
            "Reading",
            Some(display.clone()),
            from_code_mode,
        );

        let res = self
            .read_file_inner(&abs, &display, start_line, end_line, raw, force, from_code_mode)
            .await;

        match &res {
            Ok(rr) => {
                // Model `read` on an image stays inside the stretch (Option A): only explicit
                // `show()` and MCP tool images push standalone inline blocks to the transcript.
                self.stats.reads.fetch_add(1, Ordering::SeqCst);
                let settled = if rr.was_duplicate {
                    format!("Reread {display}")
                } else {
                    format!("Read {display}")
                };
                activity.finish(settled, truncate_preview(&rr.text, 600), true);
            }
            Err(e) => activity.finish(format!("Read failed: {display}"), e.to_string(), false),
        }
        res
    }

    async fn read_file_inner(
        &self,
        abs: &Path,
        display: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
        raw: bool,
        force: bool,
        from_code_mode: bool,
    ) -> Result<ReadResult> {
        security::check_path(abs, &self.chicken_home, self.fence_mode())?;
        let meta = fs::metadata(abs).with_context(|| format!("cannot stat '{}'", display))?;
        if meta.is_dir() {
            let mut entries = Vec::new();
            for e in fs::read_dir(abs)?.flatten() {
                let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                let mut name = e.file_name().to_string_lossy().to_string();
                if is_dir {
                    name.push('/');
                }
                entries.push(name);
            }
            entries.sort();
            return Ok(ReadResult {
                text: format!(
                    "[directory {display}: {} entries]\n{}",
                    entries.len(),
                    entries.join("\n")
                ),
                image: None,
                was_duplicate: false,
            });
        }

        if let Some(mime) = image_mime_for_path(abs) {
            let bytes = fs::read(abs)?;
            let b64 = BASE64.encode(&bytes);
            let img = ImageAttachment {
                path: abs.display().to_string(),
                mime_type: mime.to_string(),
                data_base64: b64,
                label: Some(display.to_string()),
            };
            return Ok(ReadResult {
                text: format!(
                    "[image attached: {display} ({mime}, {} bytes)]",
                    bytes.len()
                ),
                image: Some(img),
                was_duplicate: false,
            });
        }

        let s = start_line.unwrap_or(1).max(1);
        if end_line.is_some_and(|end| end < s) {
            bail!("end line must be at least the start line ({s})");
        }

        // For raw full-file reads (JS `read(p)` without range), preserve exact bytes directly.
        if raw && start_line.is_none() && end_line.is_none() {
            let content = fs::read_to_string(abs)
                .with_context(|| format!("failed reading UTF-8 text from '{}'", display))?;
            return Ok(ReadResult {
                text: content,
                image: None,
                was_duplicate: false,
            });
        }

        // Stream line-by-line so ranged reads of huge files don't allocate a `Vec` of every line.
        let want_end = match end_line {
            Some(end) => end,
            None if raw => usize::MAX,
            None => s.saturating_add(1999),
        };
        let file = fs::File::open(abs)
            .with_context(|| format!("failed opening '{}'", display))?;
        let mut reader = BufReader::with_capacity(64 * 1024, file);
        let mut buf = String::new();
        let mut total = 0usize;
        let mut body = String::new();
        let mut slice_lines: Vec<String> = Vec::new();
        let mut hasher = Sha256::new();
        loop {
            buf.clear();
            let n = reader
                .read_line(&mut buf)
                .with_context(|| format!("failed reading UTF-8 text from '{}'", display))?;
            if n == 0 {
                break;
            }
            total += 1;
            if total >= s && total <= want_end {
                if raw {
                    body.push_str(&buf);
                } else {
                    use std::fmt::Write;
                    // Hash exact raw bytes (preserving CRLF vs LF and final-newline state)
                    // before trimming for display so newline changes never report "unchanged".
                    hasher.update(buf.as_bytes());
                    let trimmed = buf.strip_suffix('\n').unwrap_or(&buf);
                    let trimmed = trimmed.strip_suffix('\r').unwrap_or(trimmed);
                    slice_lines.push(trimmed.to_owned());
                    writeln!(body, "{total:>5}| {trimmed}").unwrap();
                }
            }
        }
        if raw {
            return Ok(ReadResult {
                text: body,
                image: None,
                was_duplicate: false,
            });
        }
        let e = want_end.min(total);
        let sha256: [u8; 32] = hasher.finalize().into();
        let header = format!("=== {display} (lines {s}-{e} of {total}) ===\n");
        let footer = if e < total {
            format!(
                "[{} more lines remaining; next line is {}]\n",
                total - e,
                e + 1
            )
        } else {
            String::new()
        };
        let full_len = header.len() + body.len() + footer.len();
        let will_be_clipped = full_len > profile::TOOL_OUTPUT_MAX_BYTES;
        let canon = security::resolve_canonical(abs);

        // Never read or populate the direct-read cache from JS `code` calls: values read into
        // JS variables don't enter model context unless explicitly returned/logged.
        if !force && !from_code_mode {
            let prev = self.read_cache.lock().await.get(&canon).cloned();
            if let Some(prev) = prev {
                if prev.start == s && prev.end == e && prev.total == total && prev.sha256 == sha256 {
                    self.duplicate_reads_this_turn
                        .fetch_add(1, Ordering::SeqCst);
                    return Ok(ReadResult {
                        text: format!(
                            "=== {display} (lines {s}-{e} of {total}) — unchanged since earlier read (full: true returns full content) ===\n"
                        ),
                        image: None,
                        was_duplicate: true,
                    });
                }
                let same_window = prev.start == s
                    && ((prev.end == prev.total && e == total) || prev.end == e);
                if same_window && total > DIFF_MIN_LINES && !will_be_clipped {
                    let (diff_body, added, removed) =
                        render_numbered_diff(&prev.lines, &slice_lines, s, 3);
                    if !diff_body.is_empty()
                        && diff_body.len() * 100 < body.len() * DIFF_MAX_PERCENT
                    {
                        self.read_cache.lock().await.insert(
                            canon,
                            ReadSnapshot {
                                sha256,
                                lines: slice_lines,
                                start: s,
                                end: e,
                                total,
                            },
                        );
                        let mut text = format!(
                            "=== {display} (lines {s}-{e} of {total} · diff since earlier read, +{added} -{removed}; full: true returns full content) ===\n{diff_body}"
                        );
                        text.push_str(&footer);
                        return Ok(ReadResult {
                            text,
                            image: None,
                            was_duplicate: false,
                        });
                    }
                }
            }
        }

        if !from_code_mode {
            if !will_be_clipped {
                self.read_cache.lock().await.insert(
                    canon,
                    ReadSnapshot {
                        sha256,
                        lines: slice_lines,
                        start: s,
                        end: e,
                        total,
                    },
                );
            } else {
                self.read_cache.lock().await.remove(&canon);
            }
        }
        let mut text = String::with_capacity(full_len);
        text.push_str(&header);
        text.push_str(&body);
        text.push_str(&footer);
        Ok(ReadResult {
            text,
            image: None,
            was_duplicate: false,
        })
    }

    pub async fn write_file(
        &self,
        path: &str,
        content: &str,
        from_code_mode: bool,
    ) -> Result<Value> {
        let abs = self.resolve_path(path);
        let display = rel_display(&self.cwd, &abs);
        let activity = self.emit_start(
            ActivityCategory::Write,
            "Writing",
            Some(display.clone()),
            from_code_mode,
        );
        // Same per-path lock as `edit`, so a write never interleaves with a patch to the file.
        let _guard = lock_paths([abs.clone()]).await;
        let res = (|| -> Result<()> {
            security::check_path(&abs, &self.chicken_home, self.fence_mode())?;
            if let Some(p) = abs.parent() {
                fs::create_dir_all(p)?;
            }
            Ok(fs::write(&abs, content)?)
        })();
        if let Err(e) = res {
            activity.finish(format!("Write failed: {display}"), e.to_string(), false);
            return Err(e);
        }
        let lines = content.lines().count();
        let value = json!({ "path": display, "bytes": content.len(), "lines": lines });
        self.record_touched_path(&abs);
        self.invalidate_path_cache(&abs).await;
        self.stats.edits.fetch_add(1, Ordering::SeqCst);
        self.stats
            .lines_added
            .fetch_add(lines as u64, Ordering::SeqCst);
        activity.finish(
            format!("Wrote {display} ({lines} lines)"),
            value.to_string(),
            true,
        );
        Ok(value)
    }

    pub async fn edit_patch(
        &self,
        patch_text: &str,
        from_code_mode: bool,
    ) -> Result<Vec<FileDelta>> {
        let activity = self.emit_start(ActivityCategory::Edit, "Editing", None, from_code_mode);
        let res = async {
            let mode = self.fence_mode();
            for p in patch_paths(&self.cwd, patch_text) {
                security::check_path(&p, &self.chicken_home, mode)?;
            }
            // Serialized per path across the parent and every subagent; matched against current
            // disk contents and re-checked just before each file is replaced.
            apply_patch_serialized(&self.cwd, patch_text).await
        }
        .await;
        match &res {
            Ok(deltas) => {
                let total_add: usize = deltas.iter().map(|d| d.added).sum();
                let total_rem: usize = deltas.iter().map(|d| d.removed).sum();
                self.stats
                    .edits
                    .fetch_add(deltas.len() as u64, Ordering::SeqCst);
                self.stats
                    .lines_added
                    .fetch_add(total_add as u64, Ordering::SeqCst);
                self.stats
                    .lines_removed
                    .fetch_add(total_rem as u64, Ordering::SeqCst);
                for d in deltas {
                    for p in std::iter::once(&d.path).chain(&d.from) {
                        let abs = self.resolve_path(p);
                        self.record_touched_path(&abs);
                        if d.action == "deleted" || d.from.as_deref() == Some(p.as_str()) {
                            self.invalidate_path_cache(&abs).await;
                        }
                    }
                }
                let settled = if deltas.len() == 1 {
                    format!("Edited {} (+{total_add} -{total_rem})", deltas[0].path)
                } else {
                    format!("Edited {} files (+{total_add} -{total_rem})", deltas.len())
                };
                let detail = deltas
                    .iter()
                    .map(|d| format!("{} {} (+{} -{})", d.action, d.path, d.added, d.removed))
                    .collect::<Vec<_>>()
                    .join("\n");
                activity.finish(settled, detail, true);
            }
            Err(e) => activity.finish("Patch failed", e.to_string(), false),
        }
        res
    }

    async fn invalidate_path_cache(&self, abs: &Path) {
        let canon = security::resolve_canonical(abs);
        let mut cache = self.read_cache.lock().await;
        cache.remove(&canon);
        cache.remove(abs);
    }


    pub async fn show_image(&self, path: &str) -> Result<ImageAttachment> {
        let abs = self.resolve_path(path);
        security::check_path(&abs, &self.chicken_home, self.fence_mode())?;
        let mime = image_mime_for_path(&abs)
            .ok_or_else(|| anyhow!("unsupported image extension: {}", abs.display()))?;
        let bytes = fs::read(&abs)?;
        let att = ImageAttachment {
            path: abs.display().to_string(),
            mime_type: mime.to_string(),
            data_base64: BASE64.encode(&bytes),
            label: Some(rel_display(&self.cwd, &abs)),
        };
        let _ = self.events_tx.send(AgentEvent::ImageDisplayed {
            image: att.clone(),
            caption: rel_display(&self.cwd, &abs),
        });
        Ok(att)
    }
}

pub fn rel_display(cwd: &Path, path: &Path) -> String {
    path.strip_prefix(cwd)
        .map(|p| {
            if p.as_os_str().is_empty() {
                ".".to_owned()
            } else {
                p.display().to_string()
            }
        })
        .unwrap_or_else(|_| path.display().to_string())
}

pub fn image_mime_for_path(path: &Path) -> Option<&'static str> {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg") | Some("jpeg") => Some("image/jpeg"),
        Some("webp") => Some("image/webp"),
        Some("gif") => Some("image/gif"),
        _ => None,
    }
}

