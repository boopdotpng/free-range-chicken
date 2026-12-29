//! A stretch: every tool call between two pieces of prose in a turn. Astra works in long
//! silent runs (median 8 calls, p90 17, often 30+) with seconds of writing per call and well
//! under a second of tool time, so the unit worth showing is the run, not each call.
use crate::activity::StepKind;
use crate::tuning::TROUBLE_STREAK;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The model is still writing the call.
    Writing,
    Running,
    /// A recorded call with no known result, e.g. a detached job on resume.
    Unknown,
    Ok,
    Failed(String),
}

/// One model-level tool call. A `code` program is one step; its nested operations decide
/// its kind.
#[derive(Clone, Debug)]
pub struct Step {
    pub call_id: Option<String>,
    pub tool: String,
    pub base: StepKind,
    pub targets: Vec<String>,
    /// Normalized relative paths for `Read` / `Edit` steps, used to disambiguate colliding
    /// basenames (`Cargo.toml` vs `chicken-view/Cargo.toml`) across a stretch.
    pub paths: Vec<String>,
    pub outcome: Outcome,
    pub started: Instant,
    pub run_started: Option<Instant>,
    pub ended: Option<Instant>,
    /// Recorded run duration recovered on session resume.
    pub restored_run_ms: Option<u64>,
    /// Bytes of arguments streamed so far.
    pub written: usize,
    /// Kinds of operations a code program ran.
    pub ops: Vec<StepKind>,
    pub failed_ops: usize,
    /// What the one-line view can't say (a message's words, a program's operations), for
    /// Ctrl+O. Never a restatement of the step itself.
    pub notes: Vec<String>,
    /// The shell command, tidied: no `cd` preamble, env assignments or `| tail`.
    pub command: Option<String>,
    /// Optional human-readable block label supplied by the model (e.g. "Run workspace tests").
    pub description: Option<String>,
    /// Patterns a code program looked for, kept apart from the files it touched.
    pub patterns: Vec<String>,
    /// A search that found nothing. `rg` exits 1 for that; it isn't a failure.
    pub no_match: bool,
    /// The subagent this call started.
    pub agent: Option<String>,
    /// The background job this call started, and once it ended, its exit code and run time.
    pub job: Option<String>,
    pub job_ended: Option<(Option<i32>, u64)>,
    /// Line diffstat `(added, removed)` for edits.
    pub diffstat: Option<(usize, usize)>,
    /// Live streaming `(added, removed)` line counts while the model writes an edit or heredoc.
    pub live_diffstat: Option<(usize, usize)>,
    /// Live rolling stdout/stderr tail (last 2–3 lines) while a foreground shell command runs.
    pub live_tail: Vec<String>,
    /// Image file path when a `read` step inspected an image (Option A: clickable in-stretch).
    pub image_path: Option<std::path::PathBuf>,
    /// First substantive error line when a step fails.
    pub error_hint: Option<String>,
    /// Live target peeked from streaming arguments before tool execution begins.
    pub preview_target: Option<String>,
    /// Short readable hint for a QuickJS `code` block with no nested file ops.
    pub code_hint: Option<String>,
}

impl Step {
    pub fn new(call_id: Option<String>, tool: &str, now: Instant) -> Self {
        Self {
            call_id,
            tool: tool.to_owned(),
            base: StepKind::from_tool(tool),
            targets: Vec::new(),
            paths: Vec::new(),
            outcome: Outcome::Writing,
            started: now,
            run_started: None,
            ended: None,
            restored_run_ms: None,
            written: 0,
            ops: Vec::new(),
            failed_ops: 0,
            notes: Vec::new(),
            command: None,
            description: None,
            patterns: Vec::new(),
            no_match: false,
            agent: None,
            job: None,
            job_ended: None,
            diffstat: None,
            live_diffstat: None,
            live_tail: Vec::new(),
            image_path: None,
            error_hint: None,
            preview_target: None,
            code_hint: None,
        }
    }

    /// A code program counts as what it mostly did.
    pub fn kind(&self) -> StepKind {
        let mut counts: Vec<(StepKind, usize)> = Vec::new();
        for k in &self.ops {
            match counts.iter_mut().find(|(c, _)| c == k) {
                Some((_, n)) => *n += 1,
                None => counts.push((*k, 1)),
            }
        }
        counts
            .iter()
            .max_by_key(|(_, n)| *n)
            .map_or(self.base, |(k, _)| *k)
    }

    pub fn live(&self) -> bool {
        matches!(self.outcome, Outcome::Writing | Outcome::Running)
    }

    pub fn failed(&self) -> bool {
        matches!(self.outcome, Outcome::Failed(_))
    }

    pub fn reason(&self) -> Option<&str> {
        match &self.outcome {
            Outcome::Failed(r) => Some(r),
            _ => None,
        }
    }

    /// What to name this step by: patterns for a search, else files, scripts or people.
    pub fn whats(&self) -> &[String] {
        if self.kind() == StepKind::Search && !self.patterns.is_empty() {
            &self.patterns
        } else {
            &self.targets
        }
    }

    /// Its pass or fail is news: `cargo test`, and also `run.sh` when run as `tests/run.sh`.
    pub fn is_check(&self) -> bool {
        self.kind() == StepKind::Run
            && self.targets.iter().any(|t| {
                crate::activity::is_check(t)
                    || self.command.as_ref().is_some_and(|c| {
                        c.split_whitespace()
                            .any(|w| w.ends_with(t.as_str()) && crate::activity::is_check(w))
                    })
            })
    }

    /// Specifically a test runner (`cargo test`, `pytest`, `sh tests/run.sh`), vs build/lint.
    pub fn is_test_check(&self) -> bool {
        self.kind() == StepKind::Run
            && self.targets.iter().any(|t| {
                crate::activity::is_test_check(t)
                    || self.command.as_ref().is_some_and(|c| {
                        c.split_whitespace()
                            .any(|w| w.ends_with(t.as_str()) && crate::activity::is_test_check(w))
                    })
            })
    }

    /// Display targets for `Read`/`Edit` with colliding basenames disambiguated across the stretch.
    pub fn display_targets(
        &self,
        path_map: &std::collections::HashMap<String, String>,
    ) -> Vec<String> {
        if matches!(self.kind(), StepKind::Read | StepKind::Edit) && !self.paths.is_empty() {
            let mut out = Vec::new();
            for p in &self.paths {
                let norm = crate::activity::normalize_rel_path(p);
                let label = path_map
                    .get(&norm)
                    .cloned()
                    .unwrap_or_else(|| crate::activity::file_name(&norm));
                if !label.is_empty() && !out.contains(&label) {
                    out.push(label);
                }
            }
            if !out.is_empty() {
                return out;
            }
        }
        self.targets.clone()
    }

    /// How long a command ran: its job's time if it went to the background, once that ends.
    pub fn run_ms(&self) -> Option<u64> {
        if let Some((_, ms)) = self.job_ended {
            return Some(ms);
        }
        if let Some(ms) = self.restored_run_ms {
            return Some(ms);
        }
        if self.job.is_some() || !is_run(self.kind()) {
            return None;
        }
        let from = self.run_started.unwrap_or(self.started);
        Some(self.ended?.saturating_duration_since(from).as_millis() as u64)
    }

    pub fn duration(&self, now: Instant) -> Duration {
        self.ended
            .unwrap_or(now)
            .saturating_duration_since(self.started)
    }

    pub fn finish(&mut self, outcome: Outcome, now: Instant) {
        // A call with several activities fails if any of them did.
        if !self.failed() {
            self.outcome = outcome;
        }
        self.ended = Some(now);
    }
}

pub fn is_run(kind: StepKind) -> bool {
    matches!(
        kind,
        StepKind::Run | StepKind::Mcp | StepKind::Other | StepKind::Wait
    )
}

#[derive(Clone, Debug)]
pub struct Stretch {
    pub steps: Vec<Step>,
    pub started: Instant,
    /// Set when prose arrives or the turn ends.
    pub ended: Option<Instant>,
    /// Subagents started in this stretch, by activity ID.
    pub agents: Vec<String>,
    /// Background jobs started in this stretch, by job ID.
    pub jobs: Vec<String>,
}

/// How a piece of a receipt reads; frontends map these to colors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ink {
    Plain,
    /// A file, command, pattern or subagent.
    Name,
    Added,
    Removed,
    Good,
    Bad,
    Dim,
}

/// A run of receipt text in one ink.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bit {
    pub ink: Ink,
    pub text: String,
}

impl Bit {
    fn new(ink: Ink, text: impl Into<String>) -> Self {
        Self { ink, text: text.into() }
    }
}

/// One summary line of a live stretch, e.g. `ran bench.py ✓ · test_strided.py ✗ exit 1`.
#[derive(Clone, Debug, PartialEq)]
pub struct SummaryLine {
    pub verb: String,
    /// Most recent first, one per target.
    pub entries: Vec<Entry>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Entry {
    pub target: String,
    /// The latest outcome, for runs only; None while running or for reads and edits.
    pub ok: Option<bool>,
    pub reason: Option<String>,
    /// Failures of this target in a row, newest back.
    pub streak: usize,
    /// When this target last passed, if it did in this stretch.
    pub last_ok: Option<Instant>,
    /// How long its latest run took (runs only; shown when a second or more).
    pub took_ms: Option<u64>,
    /// Its latest run went to the background (`ok` is None until the job ends).
    pub background: bool,
}

/// A chronological condensed vertical storyline for a live (or unfolded) stretch.
#[derive(Clone, Debug, PartialEq)]
pub struct Storyline {
    /// Summary of older beats that rolled off the top of the live window.
    pub earlier: Option<Earlier>,
    /// Recent completed beats in chronological order (oldest first, newest last).
    pub beats: Vec<Beat>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Earlier {
    pub steps: usize,
    pub summary: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Beat {
    pub kind: StepKind,
    pub verb: String,
    pub targets: Vec<String>,
    /// Search patterns folded into an `explored` beat alongside file targets.
    pub patterns: Vec<String>,
    pub count: usize,
    pub ok: Option<bool>,
    pub failed_count: usize,
    pub reason: Option<String>,
    pub error_hint: Option<String>,
    pub diffstat: Option<(usize, usize)>,
    pub took_ms: Option<u64>,
    pub background: bool,
    /// Background job ID when this beat started a detached job (for click-to-peek).
    pub job: Option<String>,
    pub agent: Option<String>,
    /// Image path when this beat included reading an image (for click-to-expand).
    pub image_path: Option<std::path::PathBuf>,
    /// The command as a person would type it, for a shell step.
    pub command: Option<String>,
    /// Optional human-readable block label supplied by the model (e.g. "Run workspace tests").
    pub description: Option<String>,
    /// See [`Step::is_check`].
    pub check: bool,
    /// See [`Step::is_test_check`].
    pub test_check: bool,
    /// A search that came back empty.
    pub no_match: bool,
    /// What a message said or a code program did, for Ctrl+O.
    pub notes: Vec<String>,
}

impl Stretch {
    pub fn new(now: Instant) -> Self {
        Self {
            steps: Vec::new(),
            started: now,
            ended: None,
            agents: Vec::new(),
            jobs: Vec::new(),
        }
    }

    pub fn live(&self) -> bool {
        self.ended.is_none()
    }

    pub fn elapsed(&self, now: Instant) -> Duration {
        self.ended
            .unwrap_or(now)
            .saturating_duration_since(self.started)
    }

    /// The step being written or run, if any.
    pub fn current(&self) -> Option<&Step> {
        self.steps.iter().rev().find(|s| s.live())
    }

    /// The receipt as plain text.
    pub fn summary(&self) -> String {
        self.summary_named(&|_| None)
    }

    pub fn summary_named(&self, name: &dyn Fn(&str) -> Option<String>) -> String {
        self.receipt(name).into_iter().map(|b| b.text).collect()
    }

    /// Map colliding basenames across all `Read`/`Edit` paths in this stretch.
    pub fn path_map(&self) -> std::collections::HashMap<String, String> {
        let all: Vec<String> = self
            .steps
            .iter()
            .flat_map(|s| s.paths.iter().cloned())
            .collect();
        crate::activity::disambiguate_paths(&all)
    }

    /// What this stretch amounted to, by name and in order of consequence: files edited, how
    /// the commands turned out, then what was looked at. `name` knows subagents by activity ID.
    /// `Edited eggs.rs +4 −1 · tested cargo test ✓ 14s · explored 5 files, 2 searches`.
    pub fn receipt(&self, name: &dyn Fn(&str) -> Option<String>) -> Vec<Bit> {
        let map = self.path_map();
        let segments = [
            self.edits_receipt(&map),
            self.runs_receipt(),
            self.looks_receipt(&map),
            self.people_receipt(name),
        ];
        let mut out: Vec<Bit> = Vec::new();
        for segment in segments.into_iter().filter(|s| !s.is_empty()) {
            if !out.is_empty() {
                out.push(Bit::new(Ink::Dim, crate::tuning::SUMMARY_SEPARATOR));
            }
            out.extend(segment);
        }
        if out.is_empty() {
            out.push(Bit::new(Ink::Plain, "checked on background work"));
        }
        let first = &mut out[0].text;
        if let Some(c) = first.chars().next() {
            *first = c.to_uppercase().chain(first.chars().skip(1)).collect();
        }
        out
    }

    fn of(&self, kind: StepKind) -> Vec<&Step> {
        self.steps.iter().filter(|s| s.kind() == kind).collect()
    }

    fn edits_receipt(&self, path_map: &std::collections::HashMap<String, String>) -> Vec<Bit> {
        let steps = self.of(StepKind::Edit);
        if steps.is_empty() {
            return vec![];
        }
        let failed = steps.iter().filter(|s| s.failed()).count();
        let owned: Vec<String> = steps
            .iter()
            .filter(|s| !s.failed())
            .flat_map(|s| s.display_targets(path_map))
            .collect();
        let files = unique(owned.iter());
        if failed == steps.len() {
            let tried_owned: Vec<String> = steps
                .iter()
                .flat_map(|s| {
                    s.display_targets(path_map)
                        .into_iter()
                        .chain(s.preview_target.clone())
                })
                .collect();
            let tried = unique(tried_owned.iter());
            let mut out = vec![Bit::new(Ink::Bad, "couldn't edit ")];
            out.extend(names(&tried, "a file"));
            return out;
        }
        let mut out = vec![Bit::new(Ink::Plain, "edited ")];
        out.extend(names(&files, "a file"));
        let (add, del) = steps
            .iter()
            .filter_map(|s| s.diffstat)
            .fold((0, 0), |(a, d), (x, y)| (a + x, d + y));
        if add > 0 {
            out.push(Bit::new(Ink::Added, format!(" +{add}")));
        }
        if del > 0 {
            out.push(Bit::new(Ink::Removed, format!(" −{del}")));
        }
        out
    }

    /// Commands by name with their latest result: ones still failing first, then the newest.
    fn runs_receipt(&self) -> Vec<Bit> {
        let mut latest: Vec<(&str, &Step)> = Vec::new();
        for step in self.steps.iter().rev() {
            if !matches!(step.kind(), StepKind::Run | StepKind::Mcp | StepKind::Other) {
                continue;
            }
            let label = match step.targets.last() {
                Some(t) => t.as_str(),
                None if step.tool == "code" => "a script",
                None if step.tool == "handoff" => "a handoff",
                None => "a command",
            };
            if !latest.iter().any(|(l, _)| *l == label) {
                latest.push((label, step));
            }
        }
        if latest.is_empty() {
            return vec![];
        }
        latest.sort_by_key(|(_, s)| !s.failed());
        let shown: Vec<_> = latest.iter().take(crate::tuning::RECEIPT_RUNS).collect();
        let verb = if shown.iter().all(|(_, s)| s.is_test_check()) {
            "tested "
        } else if shown.iter().all(|(_, s)| s.is_check()) {
            "checked "
        } else {
            "ran "
        };
        let mut out = vec![Bit::new(Ink::Plain, verb)];
        for (i, (label, step)) in shown.iter().enumerate() {
            if i > 0 {
                out.push(Bit::new(Ink::Plain, ", "));
            }
            out.push(Bit::new(Ink::Name, *label));
            let pending = step.job.is_some() && step.job_ended.is_none();
            if let Some(reason) = step.reason() {
                out.push(Bit::new(Ink::Bad, format!(" {} {reason}", crate::tuning::FAILED_GLYPH)));
            } else if pending {
                out.push(Bit::new(Ink::Dim, format!(" {}", crate::tuning::BACKGROUND_NOTE)));
            } else if step.outcome == Outcome::Ok && step.is_check() {
                out.push(Bit::new(Ink::Good, " ✓"));
            }
        }
        if latest.len() > crate::tuning::RECEIPT_RUNS {
            let more = latest.len() - crate::tuning::RECEIPT_RUNS;
            out.push(Bit::new(Ink::Dim, format!(" +{more}")));
        }
        out
    }

    /// Reads and searches, folded together: only a lone few are worth naming.
    fn looks_receipt(&self, path_map: &std::collections::HashMap<String, String>) -> Vec<Bit> {
        let reads = self.of(StepKind::Read);
        let searches = self.of(StepKind::Search);
        if reads.is_empty() && searches.is_empty() {
            return vec![];
        }
        let failed = reads.iter().chain(&searches).filter(|s| s.failed()).count();
        if failed == reads.len() + searches.len() {
            let tried_owned: Vec<String> = reads
                .iter()
                .flat_map(|s| s.display_targets(path_map))
                .chain(searches.iter().flat_map(|s| s.whats().iter().cloned()))
                .collect();
            let tried = unique(tried_owned.iter());
            let mut out = vec![Bit::new(Ink::Bad, "couldn't read ")];
            out.extend(names(&tried, "a file"));
            return out;
        }
        let seen_owned: Vec<String> = reads
            .iter()
            .filter(|s| !s.failed())
            .flat_map(|s| s.display_targets(path_map))
            .collect();
        let seen = unique(seen_owned.iter());
        // Directory listings (`src/`, `src/, tests/`) are looking around, not reading files.
        let files: Vec<&str> = seen.into_iter().filter(|t| !t.ends_with('/')).collect();
        let patterns = unique(searches.iter().filter(|s| !s.failed()).flat_map(|s| s.whats()));
        let nested_searches: usize = reads
            .iter()
            .filter(|s| !s.failed())
            .map(|s| s.ops.iter().filter(|k| **k == StepKind::Search).count())
            .sum();
        let hunted = searches.iter().filter(|s| !s.failed()).count() + nested_searches;
        let mut out = match (files.len(), hunted) {
            (0, 0) => vec![Bit::new(Ink::Plain, "looked around")],
            (0, n) if n <= 2 && patterns.len() == n => {
                let quoted: Vec<String> = patterns.iter().map(|p| format!("\"{p}\"")).collect();
                vec![
                    Bit::new(Ink::Plain, "searched "),
                    Bit::new(Ink::Name, quoted.join(", ")),
                ]
            }
            (0, n) => vec![Bit::new(Ink::Plain, format!("searched {}", plural(n, "pattern", "patterns")))],
            (n, 0) if n <= 2 => {
                let mut out = vec![Bit::new(Ink::Plain, "read ")];
                out.extend(names(&files, "a file"));
                out
            }
            (n, 0) => vec![Bit::new(Ink::Plain, format!("read {n} files"))],
            (n, m) => vec![Bit::new(
                Ink::Plain,
                format!("explored {}, {}", plural(n, "file", "files"), plural(m, "search", "searches")),
            )],
        };
        if failed > 0 {
            out.push(Bit::new(Ink::Dim, format!(" ({failed} failed)")));
        }
        out
    }

    fn people_receipt(&self, name: &dyn Fn(&str) -> Option<String>) -> Vec<Bit> {
        let mut out = Vec::new();
        let agents = self.of(StepKind::Agent);
        if !agents.is_empty() {
            let known: Vec<String> =
                agents.iter().filter_map(|s| s.agent.as_deref().and_then(name)).collect();
            out.push(Bit::new(Ink::Plain, "started "));
            out.push(if known.len() == agents.len() && known.len() <= 3 {
                Bit::new(Ink::Name, known.join(", "))
            } else {
                Bit::new(Ink::Plain, plural(agents.len(), "agent", "agents"))
            });
        }
        let messages = self.of(StepKind::Message);
        if !messages.is_empty() {
            if !out.is_empty() {
                out.push(Bit::new(Ink::Dim, crate::tuning::SUMMARY_SEPARATOR));
            }
            let to = unique(messages.iter().flat_map(|s| &s.targets));
            if to.is_empty() {
                out.push(Bit::new(Ink::Plain, "sent a message"));
            } else {
                let to: Vec<String> = to.iter().map(|t| crate::tuning::chick_name(t)).collect();
                out.push(Bit::new(Ink::Plain, "messaged "));
                out.push(Bit::new(Ink::Name, to.join(", ")));
            }
        }
        out
    }

    /// Up to three lines: what was read, what ran (with outcomes), what was edited.
    pub fn lines(&self) -> Vec<SummaryLine> {
        let newest = |f: &dyn Fn(StepKind) -> bool| -> Vec<&Step> {
            self.steps.iter().rev().filter(|s| f(s.kind())).collect()
        };
        let mut out = Vec::new();
        let reads = targets(&newest(&|k| k == StepKind::Read), false);
        let searches = newest(&|k| k == StepKind::Search).len();
        if !reads.is_empty() {
            let verb = if self.live() { "reading" } else { "read" };
            out.push(SummaryLine {
                verb: verb.into(),
                entries: reads,
            });
        } else if searches > 0 {
            out.push(SummaryLine {
                verb: format!(
                    "searched {searches} pattern{}",
                    if searches == 1 { "" } else { "s" }
                ),
                entries: Vec::new(),
            });
        }
        let runs = newest(&is_run);
        let ran = targets(&runs, true);
        if !ran.is_empty() {
            out.push(SummaryLine {
                verb: "ran".into(),
                entries: ran,
            });
        } else if !runs.is_empty() {
            let verb = match runs.iter().filter(|s| s.failed()).count() {
                0 => format!("ran {} commands", runs.len()),
                f => format!("ran {} commands ({f} failed)", runs.len()),
            };
            out.push(SummaryLine {
                verb,
                entries: Vec::new(),
            });
        }
        let edited = targets(&newest(&|k| k == StepKind::Edit), false);
        if !edited.is_empty() {
            out.push(SummaryLine {
                verb: "edited".into(),
                entries: edited,
            });
        }
        out
    }

    /// Chronological vertical storyline of completed steps, folding consecutive related calls
    /// into single beats so a 45-call silent tirade stays compact and readable. Older beats
    /// beyond `max_beats` roll up into `Earlier`.
    pub fn storyline(&self, max_beats: usize) -> Storyline {
        roll_up(self.beats(true), max_beats)
    }

    /// Completed steps in order: folded into semantic story beats for the live view
    /// (consecutive reads + searches become one `explored` beat; checks read `tested`/`checked`),
    /// or one row per step when unfolded (`folded = false`).
    pub fn beats(&self, folded: bool) -> Vec<Beat> {
        let path_map = self.path_map();
        let mut beats: Vec<Beat> = Vec::new();
        for step in &self.steps {
            if step.live() {
                continue;
            }
            let kind = step.kind();
            let is_code_pure = step.tool == "code" && step.ops.is_empty();
            let background = step.job.is_some();
            let done = step.outcome != Outcome::Unknown && (!background || step.job_ended.is_some());
            let ok = done.then(|| !step.failed());
            let took_ms = step.run_ms();
            let check = step.is_check();
            let test_check = step.is_test_check();
            let raw_targets: Vec<String> = if matches!(kind, StepKind::Read | StepKind::Edit) {
                step.display_targets(&path_map)
            } else {
                step.whats().to_vec()
            };
            let mut targets: Vec<String> = raw_targets
                .into_iter()
                .filter(|t| !t.is_empty())
                .collect();
            let mut patterns: Vec<String> = if kind == StepKind::Search {
                // Keep search patterns in `patterns` when folded so reads & searches merge cleanly.
                if folded {
                    std::mem::take(&mut targets)
                } else {
                    Vec::new()
                }
            } else {
                step.patterns
                    .iter()
                    .filter(|p| !p.is_empty())
                    .cloned()
                    .collect()
            };
            if targets.is_empty() && patterns.is_empty() && is_code_pure {
                if let Some(h) = &step.code_hint
                    && !h.is_empty()
                {
                    targets.push(h.clone());
                }
            }
            let is_dir_only = kind == StepKind::Read
                && !targets.is_empty()
                && targets.iter().all(|t| t.ends_with('/'));
            let verb = if is_code_pure {
                "js"
            } else {
                match kind {
                    StepKind::Read if folded && (is_dir_only || !patterns.is_empty()) => "explored",
                    StepKind::Read => "read",
                    StepKind::Search => "searched",
                    StepKind::Edit => "edited",
                    StepKind::Run if test_check => "tested",
                    StepKind::Run if check => "checked",
                    StepKind::Run => "ran",
                    StepKind::Agent => "started",
                    StepKind::Message => "messaged",
                    StepKind::Mcp => "mcp",
                    StepKind::Wait => "waited",
                    StepKind::Other => "ran",
                }
            };
            let reason = step.reason().map(str::to_owned);
            let error_hint = step.failed().then(|| step.error_hint.clone()).flatten();

            // If this step succeeded for a target that failed earlier, clear stale error hints
            // on earlier beats for the same target so only active/unresolved errors stay pinned.
            if ok == Some(true) && !targets.is_empty() {
                for prev in &mut beats {
                    if prev.ok == Some(false) && prev.targets == targets {
                        prev.error_hint = None;
                    }
                }
            }

            let is_explore = |k: StepKind| matches!(k, StepKind::Read | StepKind::Search);

            // Decide whether to fold into the previous beat.
            let fold = folded && beats.last().is_some_and(|prev| {
                if prev.background != background {
                    return false;
                }
                if is_explore(prev.kind) && is_explore(kind) {
                    return prev.ok == Some(true) && ok == Some(true);
                }
                if prev.kind != kind || prev.verb != verb || prev.no_match != step.no_match {
                    return false;
                }
                match kind {
                    StepKind::Edit => prev.ok == Some(true) && ok == Some(true),
                    // Consecutive identical failed runs fold into `cargo test ✗ exit 101 ×3`.
                    StepKind::Run => {
                        prev.ok == Some(false)
                            && ok == Some(false)
                            && prev.targets == targets
                            && !targets.is_empty()
                    }
                    _ => false,
                }
            });

            if fold {
                let prev = beats.last_mut().expect("checked");
                prev.count += 1;
                prev.notes.extend(step.notes.iter().cloned());
                if step.failed() {
                    prev.failed_count += 1;
                    prev.reason = reason.or(prev.reason.take());
                    prev.error_hint = error_hint.or(prev.error_hint.take());
                }
                for t in targets {
                    if !prev.targets.contains(&t) {
                        prev.targets.push(t);
                    }
                }
                for p in patterns.drain(..) {
                    if !prev.patterns.contains(&p) {
                        prev.patterns.push(p);
                    }
                }
                if is_explore(prev.kind) && is_explore(kind) {
                    // Once a beat mixes reads and searches (or directory listings), call it `explored`.
                    let has_files = prev.targets.iter().any(|t| !t.ends_with('/'));
                    let has_dirs = prev.targets.iter().any(|t| t.ends_with('/'));
                    let has_patterns = !prev.patterns.is_empty();
                    if has_files && !has_dirs && !has_patterns && prev.kind == StepKind::Read && kind == StepKind::Read {
                        prev.verb = "read".to_owned();
                    } else if !has_files && !has_dirs && prev.kind == StepKind::Search && kind == StepKind::Search {
                        prev.verb = "searched".to_owned();
                    } else {
                        prev.verb = "explored".to_owned();
                        prev.kind = StepKind::Read;
                    }
                    // A multi-step exploration beat isn't an empty search.
                    if prev.count > 1 {
                        prev.no_match = false;
                    }
                }
                if let Some((a, d)) = step.diffstat {
                    let (pa, pd) = prev.diffstat.unwrap_or((0, 0));
                    prev.diffstat = Some((pa + a, pd + d));
                }
                if let Some(ms) = took_ms {
                    prev.took_ms = Some(ms);
                }
                if let Some(p) = &step.image_path {
                    prev.image_path = Some(p.clone());
                }
            } else {
                // Dedupe targets/patterns within a single step (e.g. a code block reading a file twice).
                let mut deduped = Vec::new();
                for t in targets {
                    if !deduped.contains(&t) {
                        deduped.push(t);
                    }
                }
                let mut deduped_patterns = Vec::new();
                for p in patterns {
                    if !deduped_patterns.contains(&p) {
                        deduped_patterns.push(p);
                    }
                }
                // For a lone search beat in folded mode, keep `targets` empty and `patterns` filled
                // (or move to `targets` only in unfolded mode).
                beats.push(Beat {
                    kind,
                    verb: verb.to_owned(),
                    targets: deduped,
                    patterns: deduped_patterns,
                    count: 1,
                    ok,
                    failed_count: usize::from(step.failed()),
                    reason,
                    error_hint,
                    diffstat: step.diffstat,
                    took_ms,
                    background,
                    job: step.job.clone(),
                    agent: step.agent.clone(),
                    image_path: step.image_path.clone(),
                    command: step.command.clone(),
                    description: step.description.clone(),
                    check,
                    test_check,
                    no_match: step.no_match,
                    notes: step.notes.clone(),
                });
            }
        }
        beats
    }

    /// Failed steps in a row at the end of the stretch.
    pub fn fail_streak(&self) -> usize {
        self.steps
            .iter()
            .rev()
            .filter(|s| !s.live())
            .take_while(|s| s.failed())
            .count()
    }

    /// The model keeps failing: several steps in a row, or the same target again and again.
    pub fn trouble(&self) -> bool {
        self.fail_streak() >= TROUBLE_STREAK
            || self
                .lines()
                .iter()
                .flat_map(|l| &l.entries)
                .any(|e| e.streak >= TROUBLE_STREAK)
    }
}

/// Keep the newest beats and count the rest.
fn roll_up(mut beats: Vec<Beat>, max_beats: usize) -> Storyline {
        // Never collapse a single beat into a 1-row summary: that saves zero rows and hides detail.
        if beats.len() <= max_beats + 1 {
            return Storyline {
                earlier: None,
                beats,
            };
        }
        let drop = beats.len() - max_beats;
        let old: Vec<Beat> = beats.drain(..drop).collect();
        let steps: usize = old.iter().map(|b| b.count).sum();
        let mut read = 0usize;
        let mut search = 0usize;
        let mut ran = 0usize;
        let mut ran_fail = 0usize;
        let mut edited = 0usize;
        let mut other = 0usize;
        for b in &old {
            match b.kind {
                StepKind::Read => read += b.count,
                StepKind::Search => search += b.count,
                StepKind::Edit => edited += b.count,
                StepKind::Run => {
                    ran += b.count;
                    ran_fail += b.failed_count;
                }
                _ => other += b.count,
            }
        }
        let mut parts = Vec::new();
        if read > 0 {
            parts.push(format!("{read} read{}", if read == 1 { "" } else { "s" }));
        }
        if search > 0 {
            parts.push(format!("{search} search{}", if search == 1 { "" } else { "es" }));
        }
        if ran > 0 {
            let cmd = format!("{ran} command{}", if ran == 1 { "" } else { "s" });
            if ran_fail > 0 {
                parts.push(format!("{cmd} ({ran_fail} failed)"));
            } else {
                parts.push(cmd);
            }
        }
        if edited > 0 {
            parts.push(format!("{edited} edit{}", if edited == 1 { "" } else { "s" }));
        }
        if other > 0 {
            parts.push(format!("{other} other"));
        }
        Storyline {
            earlier: Some(Earlier {
                steps,
                summary: parts.join(", "),
            }),
            beats,
        }
    }

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

/// Non-empty strings in first-seen order.
fn unique<'a>(items: impl Iterator<Item = &'a String>) -> Vec<&'a str> {
    let mut out: Vec<&str> = Vec::new();
    for t in items.filter(|t| !t.is_empty()) {
        if !out.contains(&t.as_str()) {
            out.push(t);
        }
    }
    out
}

/// `a.rs, b.rs, c.rs`, or `a.rs, b.rs +4` past the limit.
fn names(all: &[&str], none: &str) -> Vec<Bit> {
    let max = crate::tuning::RECEIPT_FILES;
    if all.is_empty() {
        return vec![Bit::new(Ink::Plain, none)];
    }
    if all.len() <= max {
        return vec![Bit::new(Ink::Name, all.join(", "))];
    }
    vec![
        Bit::new(Ink::Name, all[..max - 1].join(", ")),
        Bit::new(Ink::Dim, format!(" +{}", all.len() - (max - 1))),
    ]
}

/// One entry per target, newest first. With `outcomes`, each carries its latest result, its
/// failure streak and when it last passed.
fn targets(steps: &[&Step], outcomes: bool) -> Vec<Entry> {
    let mut out: Vec<(Entry, bool)> = Vec::new();
    for step in steps {
        let done = !step.live() && step.outcome != Outcome::Unknown;
        for target in step.targets.iter().filter(|t| !t.is_empty()) {
            if let Some((e, counting)) = out.iter_mut().find(|(e, _)| e.target == *target) {
                // An older step of a target already listed: extend its streak, or find when it
                // last passed.
                if outcomes && done {
                    if step.failed() && *counting {
                        e.streak += 1;
                    } else {
                        *counting = false;
                        if !step.failed() && e.last_ok.is_none() {
                            e.last_ok = step.ended;
                        }
                    }
                }
                continue;
            }
            let failed = outcomes && step.failed();
            let background = outcomes && step.job.is_some();
            // A backgrounded call is done only when its job is.
            let done = done && (step.job.is_none() || step.job_ended.is_some());
            let took_ms = match step.job_ended {
                Some((_, ms)) => Some(ms),
                None if done && !background => step.ended.map(|e| {
                    let from = step.run_started.unwrap_or(step.started);
                    e.saturating_duration_since(from).as_millis() as u64
                }),
                None => None,
            };
            out.push((
                Entry {
                    target: target.clone(),
                    took_ms: took_ms.filter(|_| outcomes),
                    background,
                    ok: (outcomes && done).then(|| !step.failed()),
                    reason: step.reason().filter(|_| outcomes).map(str::to_owned),
                    streak: usize::from(failed),
                    last_ok: (outcomes && done && !step.failed())
                        .then_some(step.ended)
                        .flatten(),
                },
                failed,
            ));
        }
    }
    out.into_iter().map(|(e, _)| e).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(tool: &str, target: &str, outcome: Outcome, t: Instant) -> Step {
        let mut s = Step::new(None, tool, t);
        if !target.is_empty() {
            s.targets.push(target.into());
        }
        if !matches!(outcome, Outcome::Writing | Outcome::Running) {
            s.ended = Some(t);
        }
        s.outcome = outcome;
        s
    }

    #[test]
    fn summarizes_a_run_of_calls() {
        let t = Instant::now();
        let mut st = Stretch::new(t);
        for f in ["a.py", "b.py", "a.py"] {
            st.steps.push(step("read", f, Outcome::Ok, t));
        }
        st.steps.push(step("grep", "", Outcome::Ok, t));
        st.steps.push(step("grep", "", Outcome::Ok, t));
        st.steps.push(step("bash", "bench.py", Outcome::Ok, t));
        st.steps
            .push(step("bash", "test.py", Outcome::Failed("exit 1".into()), t));
        st.steps.push(step("edit", "kernel.py", Outcome::Ok, t));
        assert_eq!(
            st.summary(),
            "Edited kernel.py · ran test.py ✗ exit 1, bench.py · explored 2 files, 2 searches"
        );
        let lines = st.lines();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0].verb, "reading");
        let reads: Vec<_> = lines[0].entries.iter().map(|e| e.target.as_str()).collect();
        assert_eq!(reads, ["a.py", "b.py"], "newest first, deduped");
        assert_eq!(lines[1].entries[0].reason.as_deref(), Some("exit 1"));
        assert_eq!(lines[1].entries[1].ok, Some(true));
        assert!(!st.trouble());
        st.ended = Some(t);
        assert_eq!(st.lines()[0].verb, "read");
    }

    #[test]
    fn summaries_name_every_count_and_what_failed() {
        let t = Instant::now();
        let mut st = Stretch::new(t);
        st.steps.push(step("grep", "", Outcome::Ok, t));
        for _ in 0..4 {
            st.steps.push(step("bash", "cargo test", Outcome::Ok, t));
        }
        assert_eq!(st.summary(), "Tested cargo test ✓ · searched 1 pattern");
        st.steps.push(step("read", "a.rs", Outcome::Failed("not found".into()), t));
        let mut agent = step("agent", "", Outcome::Ok, t);
        agent.agent = Some("act-1".into());
        st.steps.push(agent);
        assert_eq!(
            st.summary(),
            "Tested cargo test ✓ · searched 1 pattern (1 failed) · started 1 agent"
        );
        let named = st.summary_named(&|id| (id == "act-1").then(|| "agent-1".to_owned()));
        assert!(named.ends_with("started agent-1"), "{named}");
    }

    #[test]
    fn receipts_tell_how_things_ended() {
        let t = Instant::now();
        let mut st = Stretch::new(t);
        st.steps.push(step("read", "./", Outcome::Ok, t));
        assert_eq!(st.summary(), "Looked around", "a listing is not a file");
        st.steps.push(step("read", "a.rs", Outcome::Ok, t));
        assert_eq!(st.summary(), "Read a.rs");
        // Failed, fixed, passed: only the ending matters.
        st.steps.push(step("bash", "cargo test", Outcome::Failed("exit 101".into()), t));
        let mut e = step("edit", "a.rs", Outcome::Ok, t);
        e.diffstat = Some((4, 1));
        st.steps.push(e);
        st.steps.push(step("bash", "cargo test", Outcome::Ok, t));
        assert_eq!(st.summary(), "Edited a.rs +4 −1 · tested cargo test ✓ · read a.rs");
        // Something still failing outranks newer successes; the rest are counted.
        st.steps.push(step("bash", "cargo clippy", Outcome::Failed("exit 1".into()), t));
        st.steps.push(step("bash", "git status", Outcome::Ok, t));
        st.steps.push(step("bash", "git diff", Outcome::Ok, t));
        assert_eq!(
            st.summary(),
            "Edited a.rs +4 −1 · ran cargo clippy ✗ exit 1, git diff +2 · read a.rs"
        );
        for f in ["b.rs", "c.rs", "d.rs"] {
            st.steps.push(step("edit", f, Outcome::Ok, t));
        }
        assert!(st.summary().starts_with("Edited a.rs, b.rs +2 +4 −1"), "{}", st.summary());
        let mut st = Stretch::new(t);
        st.steps.push(step("read", "gone.rs", Outcome::Failed("not found".into()), t));
        assert_eq!(st.summary(), "Couldn't read gone.rs");
    }

    #[test]
    fn background_runs_finish_with_their_job() {
        let t = Instant::now();
        let mut st = Stretch::new(t);
        let mut s = step("bash", "cargo test", Outcome::Ok, t);
        s.job = Some("job-1".into());
        st.steps.push(s);
        let e = &st.lines()[0].entries[0];
        assert_eq!((e.ok, e.background), (None, true), "running in the background");
        st.steps[0].job_ended = Some((Some(0), 8700));
        let e = &st.lines()[0].entries[0];
        assert_eq!((e.ok, e.took_ms), (Some(true), Some(8700)));
        st.steps[0].job_ended = Some((Some(2), 8700));
        st.steps[0].outcome = Outcome::Failed("exit 2".into());
        assert_eq!(st.summary(), "Tested cargo test ✗ exit 2");
    }

    #[test]
    fn repeated_failures_are_trouble() {
        let t = Instant::now();
        let mut st = Stretch::new(t);
        st.steps.push(step("bash", "test.py", Outcome::Ok, t));
        for _ in 0..4 {
            st.steps
                .push(step("bash", "test.py", Outcome::Failed("exit 1".into()), t));
            st.steps.push(step("read", "x.py", Outcome::Ok, t));
        }
        assert_eq!(st.fail_streak(), 0);
        let ran = &st.lines()[1].entries[0];
        assert_eq!((ran.streak, ran.last_ok.is_some()), (4, true));
        assert!(st.trouble());
        // Three failures in a row of anything also counts.
        let mut st = Stretch::new(t);
        for f in ["a", "b", "c"] {
            st.steps.push(step("bash", f, Outcome::Failed("exit 2".into()), t));
        }
        assert!(st.trouble());
    }

    #[test]
    fn code_programs_take_the_kind_of_their_operations() {
        let t = Instant::now();
        let mut s = Step::new(None, "code", t);
        assert_eq!(s.kind(), StepKind::Run);
        s.ops = vec![StepKind::Read, StepKind::Read, StepKind::Search];
        assert_eq!(s.kind(), StepKind::Read);
    }

    #[test]
    fn storyline_folds_chronological_beats_and_rolls_up_earlier() {
        let t = Instant::now();
        let mut st = Stretch::new(t);
        // 3 consecutive reads fold into 1 beat
        for f in ["a.rs", "b.rs", "c.rs"] {
            st.steps.push(step("read", f, Outcome::Ok, t));
        }
        // 1 edit with diffstat
        let mut e1 = step("edit", "patch.rs", Outcome::Ok, t);
        e1.diffstat = Some((12, 4));
        st.steps.push(e1);
        // 2 consecutive failed runs of same command fold into 1 beat with count=2
        for _ in 0..2 {
            let mut r = step("bash", "cargo test", Outcome::Failed("exit 101".into()), t);
            r.error_hint = Some("panicked at patch.rs:512".into());
            st.steps.push(r);
        }
        // Another read + edit + passing run
        st.steps.push(step("read", "engine.rs", Outcome::Ok, t));
        st.steps.push(step("edit", "patch.rs", Outcome::Ok, t));
        st.steps.push(step("bash", "cargo test", Outcome::Ok, t));

        let full = st.storyline(10);
        assert!(full.earlier.is_none());
        assert_eq!(full.beats.len(), 6);
        assert_eq!(full.beats[0].verb, "read");
        assert_eq!(full.beats[0].targets, ["a.rs", "b.rs", "c.rs"]);
        assert_eq!(full.beats[1].diffstat, Some((12, 4)));
        assert_eq!(full.beats[2].failed_count, 2);
        // Later passing `cargo test` cleared the stale error hint on the earlier failed beat.
        assert_eq!(full.beats[2].error_hint, None);

        // 6 beats with max_beats=5 keeps all 6 instead of replacing 1 beat with a 1-beat rollup.
        let no_single_rollup = st.storyline(5);
        assert!(no_single_rollup.earlier.is_none());
        assert_eq!(no_single_rollup.beats.len(), 6);

        let capped = st.storyline(3);
        let earlier = capped.earlier.unwrap();
        assert_eq!(earlier.steps, 6);
        assert!(earlier.summary.contains("3 reads"), "{}", earlier.summary);
        assert!(earlier.summary.contains("2 commands (2 failed)"), "{}", earlier.summary);
        assert_eq!(capped.beats.len(), 3);
        assert_eq!(capped.beats[2].verb, "tested");
        assert_eq!(capped.beats[2].ok, Some(true));
    }

    #[test]
    fn storyline_folds_reads_and_searches_into_explored_beat() {
        let t = Instant::now();
        let mut st = Stretch::new(t);
        st.steps.push(step("read", "README.md", Outcome::Ok, t));
        st.steps.push(step("read", "src/, tests/", Outcome::Ok, t));
        st.steps.push(step("grep", "cartons", Outcome::Ok, t));
        st.steps.push(step("read", "eggs.sh", Outcome::Ok, t));
        let mut empty_search = step("grep", "CARTON_SIZE", Outcome::Ok, t);
        empty_search.no_match = true;
        st.steps.push(empty_search);
        let story = st.storyline(10);
        assert_eq!(story.beats.len(), 1);
        let b = &story.beats[0];
        assert_eq!(b.verb, "explored");
        assert_eq!(b.targets, ["README.md", "src/, tests/", "eggs.sh"]);
        assert_eq!(b.patterns, ["cartons", "CARTON_SIZE"]);
        assert!(!b.no_match);
    }

    #[test]
    fn colliding_paths_disambiguate_in_receipts_and_beats() {
        let t = Instant::now();
        let mut st = Stretch::new(t);
        let mut s1 = step("read", "Cargo.toml", Outcome::Ok, t);
        s1.paths.push("Cargo.toml".into());
        let mut s2 = step("read", "Cargo.toml", Outcome::Ok, t);
        s2.paths.push("crates/chicken-view/Cargo.toml".into());
        st.steps.push(s1);
        st.steps.push(s2);
        assert_eq!(st.summary(), "Read Cargo.toml, chicken-view/Cargo.toml");
        let beats = st.beats(false);
        assert_eq!(beats[0].targets, ["Cargo.toml"]);
        assert_eq!(beats[1].targets, ["chicken-view/Cargo.toml"]);
    }
}
