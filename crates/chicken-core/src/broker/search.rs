//! Workspace file discovery (`glob`) and parallel regex search (`grep`).
use super::{Activity, ToolBroker, rel_display};
use crate::security::{self, FenceMode};
use crate::types::ActivityCategory;
use anyhow::{Result, bail};
use globset::GlobBuilder;
use ignore::{WalkBuilder, WalkState};
use regex::RegexBuilder;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Debug, Clone, Default)]
pub struct SearchOptions {
    pub hidden: Option<bool>,
    pub no_ignore: bool,
    pub limit: Option<usize>,
    pub max_line_chars: Option<usize>,
}

impl ToolBroker {
    fn search(
        &self,
        pattern: &str,
        root: Option<&str>,
        from_code_mode: bool,
    ) -> (Activity<'_>, Search) {
        let base = root.map_or_else(|| self.cwd.clone(), |path| self.resolve_path(path));
        let activity = self.emit_start(
            ActivityCategory::Search,
            "Searching",
            Some(pattern.to_owned()),
            from_code_mode,
        );
        self.stats.searches.fetch_add(1, Ordering::SeqCst);
        let search = Search {
            base,
            cwd: self.cwd.clone(),
            chicken_home: self.chicken_home.clone(),
            fence: self.fence_mode(),
            pattern: pattern.to_owned(),
        };
        (activity, search)
    }

    pub async fn glob_files(
        &self,
        pattern: &str,
        root: Option<&str>,
        opts: SearchOptions,
        from_code_mode: bool,
    ) -> Result<Vec<String>> {
        let (activity, search) = self.search(pattern, root, from_code_mode);
        let res = tokio::task::spawn_blocking(move || search.glob(&opts)).await?;
        match &res {
            Ok(list) => activity.finish(
                format!("Found {} files matching `{pattern}`", list.len()),
                list[..list.len().min(20)].join("\n"),
                true,
            ),
            Err(e) => activity.finish(format!("Glob failed: {pattern}"), e.to_string(), false),
        }
        res
    }

    pub async fn grep_files(
        &self,
        pattern: &str,
        path: Option<&str>,
        glob_pat: Option<&str>,
        opts: SearchOptions,
        from_code_mode: bool,
    ) -> Result<Vec<Value>> {
        let (activity, search) = self.search(pattern, path, from_code_mode);
        let glob = glob_pat.map(str::to_owned);
        let res = tokio::task::spawn_blocking(move || search.grep(glob.as_deref(), &opts)).await?;
        match &res {
            Ok(hits) => activity.finish(
                format!("Found {} matches for `{pattern}`", hits.len()),
                format!("{} matches", hits.len()),
                true,
            ),
            Err(e) => activity.finish(format!("Grep failed: {pattern}"), e.to_string(), false),
        }
        res
    }
}

struct Search {
    base: PathBuf,
    cwd: PathBuf,
    chicken_home: PathBuf,
    fence: FenceMode,
    pattern: String,
}

impl Search {
    fn check_root(&self) -> Result<()> {
        security::check_path(&self.base, &self.chicken_home, self.fence)?;
        if !self.base.exists() {
            bail!("path not found: {}", self.base.display());
        }
        Ok(())
    }

    /// The parallel walker scopes its workers to this call, so they can borrow the
    /// common matcher and fence while each visitor keeps its own searcher state.
    fn walk<F>(
        &self,
        glob: Option<&str>,
        hidden: bool,
        no_ignore: bool,
        done: impl Fn() -> bool + Sync,
        visitor: impl Fn() -> F,
    ) -> Result<()>
    where
        F: FnMut(&Path, String) -> WalkState + Send,
    {
        let matcher = glob
            .map(|pat| GlobBuilder::new(pat).literal_separator(false).build())
            .transpose()?
            .map(|g| g.compile_matcher());
        let has_sep = glob.is_some_and(|g| g.contains('/'));
        let base = security::resolve_canonical(&self.base);
        let cwd_canon = security::resolve_canonical(&self.cwd);
        let protected =
            security::ProtectedMatcher::for_root(&base, &self.chicken_home, self.fence);
        let mut builder = WalkBuilder::new(&base);
        builder.hidden(!hidden);
        if no_ignore {
            builder
                .git_ignore(false)
                .git_global(false)
                .git_exclude(false)
                .ignore(false);
        }
        builder
            .build_parallel()
            .run(|| {
                let (matcher, protected, done, base, cwd_canon) =
                    (&matcher, &protected, &done, &base, &cwd_canon);
                let mut visit = visitor();
                Box::new(move |entry| {
                    if done() {
                        return WalkState::Quit;
                    }
                    let Ok(entry) = entry else {
                        return WalkState::Continue;
                    };
                    let Some(ft) = entry.file_type().filter(|t| t.is_file()) else {
                        return WalkState::Continue;
                    };
                    let path = entry.path();
                    let rel = rel_display(cwd_canon, path);
                    if let Some(matcher) = matcher {
                        let matched = matcher.is_match(rel_display(base, path))
                            || matcher.is_match(&rel)
                            || (!has_sep && path.file_name().is_some_and(|n| matcher.is_match(n)));
                        if !matched {
                            return WalkState::Continue;
                        }
                    }
                    if protected.is_protected(path, ft.is_symlink()) {
                        return WalkState::Continue;
                    }
                    visit(path, rel)
                })
            });
        Ok(())
    }

    fn glob(&self, opts: &SearchOptions) -> Result<Vec<String>> {
        let max_hits = opts.limit.unwrap_or(5000).max(1);
        self.check_root()?;
        let hidden = opts
            .hidden
            .unwrap_or_else(|| self.pattern.starts_with('.') || self.pattern.contains("/."));
        let found = std::sync::Mutex::new(Vec::new());
        let count = AtomicUsize::new(0);
        let done = || count.load(Ordering::Relaxed) >= max_hits;
        self.walk(Some(&self.pattern), hidden, opts.no_ignore, done, || {
            |_, rel| {
                if count.fetch_add(1, Ordering::Relaxed) >= max_hits {
                    return WalkState::Quit;
                }
                found.lock().unwrap().push(rel);
                WalkState::Continue
            }
        })?;
        let mut out = found.into_inner().unwrap();
        out.sort();
        Ok(out)
    }

    fn grep(&self, glob: Option<&str>, opts: &SearchOptions) -> Result<Vec<Value>> {
        use grep_regex::RegexMatcher;
        use grep_searcher::sinks::UTF8;
        use grep_searcher::{BinaryDetection, SearcherBuilder};

        self.check_root()?;
        let limit = opts.limit.unwrap_or(500).max(1);
        let max_line = opts.max_line_chars.unwrap_or(300).max(40);
        let hidden = opts.hidden.unwrap_or(false);
        let re = RegexBuilder::new(&self.pattern).build()?;
        let matcher = RegexMatcher::new(&self.pattern)?;
        let hits = std::sync::Mutex::new(Vec::new());
        let count = AtomicUsize::new(0);
        let quit = AtomicBool::new(false);
        let done = || quit.load(Ordering::Relaxed);
        self.walk(glob, hidden, opts.no_ignore, done, || {
            let (matcher, re, hits, quit, count) = (&matcher, &re, &hits, &quit, &count);
            let mut searcher = SearcherBuilder::new()
                .binary_detection(BinaryDetection::quit(b'\x00'))
                .line_number(true)
                .build();
            move |path, rel| {
                let mut file_hits = Vec::new();
                let _ = searcher.search_path(
                    matcher,
                    path,
                    UTF8(|line_num, line| {
                        if done() {
                            return Ok(false);
                        }
                        let trimmed = line.trim_end_matches(['\r', '\n']);
                        let snippet = if let Some(m) = re.find(trimmed) {
                            snippet_around_match(trimmed, m.start(), m.end(), max_line)
                        } else {
                            trimmed.chars().take(max_line).collect()
                        };
                        file_hits.push(json!({ "file": rel, "line": line_num, "text": snippet }));
                        if count.fetch_add(1, Ordering::Relaxed) + 1 >= limit {
                            quit.store(true, Ordering::Relaxed);
                            return Ok(false);
                        }
                        Ok(true)
                    }),
                );
                if !file_hits.is_empty() {
                    hits.lock().unwrap().extend(file_hits);
                }
                if done() {
                    WalkState::Quit
                } else {
                    WalkState::Continue
                }
            }
        })?;
        let mut out = hits.into_inner().unwrap();
        out.sort_by(|a, b| {
            let line = |v: &Value| v["line"].as_u64().unwrap_or(0);
            a["file"]
                .as_str()
                .cmp(&b["file"].as_str())
                .then_with(|| line(a).cmp(&line(b)))
        });
        out.truncate(limit);
        Ok(out)
    }
}


/// Extract a snippet of at most `max_chars` characters from `line`, centered around the byte
/// range `[match_start, match_end)` when the line is longer than `max_chars`, so matches near
/// the end of long NDJSON or minified lines are always visible.
fn snippet_around_match(line: &str, match_start: usize, match_end: usize, max_chars: usize) -> String {
    let total_chars = line.chars().count();
    if total_chars <= max_chars {
        return line.to_owned();
    }
    let char_offsets: Vec<usize> = line.char_indices().map(|(b, _)| b).collect();
    let m_start_c = char_offsets.partition_point(|&b| b < match_start);
    let m_end_c = char_offsets.partition_point(|&b| b < match_end).max(m_start_c);
    let m_len_c = m_end_c - m_start_c;

    let half_ctx = max_chars.saturating_sub(m_len_c) / 2;
    let mut start_c = m_start_c.saturating_sub(half_ctx);
    let mut end_c = (start_c + max_chars).min(total_chars);
    if end_c == total_chars {
        start_c = total_chars.saturating_sub(max_chars);
    }
    if m_end_c > end_c {
        end_c = m_end_c.min(total_chars);
        start_c = end_c.saturating_sub(max_chars);
    }
    let start_b = char_offsets[start_c];
    let end_b = if end_c < total_chars {
        char_offsets[end_c]
    } else {
        line.len()
    };
    let mut out = String::with_capacity(end_b - start_b + 6);
    if start_c > 0 {
        out.push('…');
    }
    out.push_str(&line[start_b..end_b]);
    if end_c < total_chars {
        out.push('…');
    }
    out
}
