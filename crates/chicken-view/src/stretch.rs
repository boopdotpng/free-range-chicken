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
    pub outcome: Outcome,
    pub started: Instant,
    pub run_started: Option<Instant>,
    pub ended: Option<Instant>,
    /// Bytes of arguments streamed so far.
    pub written: usize,
    /// Kinds of operations a code program ran.
    pub ops: Vec<StepKind>,
    pub failed_ops: usize,
    /// Settled labels, shown only in the expanded view.
    pub details: Vec<String>,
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
            outcome: Outcome::Writing,
            started: now,
            run_started: None,
            ended: None,
            written: 0,
            ops: Vec::new(),
            failed_ops: 0,
            details: Vec::new(),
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
    pub count: usize,
    pub ok: Option<bool>,
    pub failed_count: usize,
    pub reason: Option<String>,
    pub error_hint: Option<String>,
    pub diffstat: Option<(usize, usize)>,
    pub took_ms: Option<u64>,
    pub background: bool,
    pub agent: Option<String>,
    /// Image path when this beat included reading an image (for click-to-expand).
    pub image_path: Option<std::path::PathBuf>,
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

    fn unique_targets(&self, kind: StepKind) -> usize {
        let mut t: Vec<&String> = self
            .steps
            .iter()
            .filter(|s| s.kind() == kind)
            .flat_map(|s| &s.targets)
            .collect();
        t.sort();
        t.dedup();
        t.len()
    }

    /// `Edited 3 files · ran 5 commands (2 failed) · read 52 files · searched 1 pattern`.
    pub fn summary(&self) -> String {
        self.summary_named(&|_| None)
    }

    /// The summary with subagents named (`started agent-1`) when `name` knows them by
    /// activity ID. Every count has its noun; failures sit on the kind that failed; edits come
    /// first, then kinds with failures, then commands, reads, searches, agents, messages.
    pub fn summary_named(&self, name: &dyn Fn(&str) -> Option<String>) -> String {
        let of = |f: &dyn Fn(StepKind) -> bool| -> Vec<&Step> {
            self.steps.iter().filter(|s| f(s.kind())).collect()
        };
        let plural = |n: usize, one: &str, many: &str| {
            if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
        };
        // (rank, phrase, failures)
        let mut parts: Vec<(usize, String, usize)> = Vec::new();
        let failed = |steps: &[&Step]| steps.iter().filter(|s| s.failed()).count();
        let edits = of(&|k| k == StepKind::Edit);
        if !edits.is_empty() {
            let n = self.unique_targets(StepKind::Edit).max(1);
            parts.push((0, format!("edited {}", plural(n, "file", "files")), failed(&edits)));
        }
        let runs = of(&is_run);
        if !runs.is_empty() {
            let text = format!("ran {}", plural(runs.len(), "command", "commands"));
            parts.push((2, text, failed(&runs)));
        }
        let reads = of(&|k| k == StepKind::Read);
        if !reads.is_empty() {
            let n = self.unique_targets(StepKind::Read).max(1);
            parts.push((3, format!("read {}", plural(n, "file", "files")), failed(&reads)));
        }
        let searches = of(&|k| k == StepKind::Search);
        if !searches.is_empty() {
            let text = format!("searched {}", plural(searches.len(), "pattern", "patterns"));
            parts.push((4, text, failed(&searches)));
        }
        let agents = of(&|k| k == StepKind::Agent);
        if !agents.is_empty() {
            let names: Vec<String> = agents
                .iter()
                .filter_map(|s| s.agent.as_deref().and_then(name))
                .collect();
            let text = if !names.is_empty() && names.len() == agents.len() && names.len() <= 3 {
                format!("started {}", names.join(", "))
            } else {
                format!("started {}", plural(agents.len(), "agent", "agents"))
            };
            parts.push((5, text, failed(&agents)));
        }
        let messages = of(&|k| k == StepKind::Message);
        if !messages.is_empty() {
            let text = format!("sent {}", plural(messages.len(), "message", "messages"));
            parts.push((6, text, failed(&messages)));
        }
        // Kinds with failures move up behind edits.
        parts.sort_by_key(|(rank, _, f)| match (*rank, *f) {
            (0, _) => 0,
            (r, f) if f > 0 => 1 + r,
            (r, _) => 10 + r,
        });
        let s = parts
            .into_iter()
            .map(|(_, text, f)| if f > 0 { format!("{text} ({f} failed)") } else { text })
            .collect::<Vec<_>>()
            .join(crate::tuning::SUMMARY_SEPARATOR);
        let mut chars = s.chars();
        match chars.next() {
            Some(c) => c.to_uppercase().chain(chars).collect(),
            None => s,
        }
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
        let mut beats: Vec<Beat> = Vec::new();
        for step in &self.steps {
            if step.live() {
                continue;
            }
            let kind = step.kind();
            let is_code_pure = step.tool == "code" && step.ops.is_empty();
            let background = step.job.is_some();
            let done = !background || step.job_ended.is_some();
            let ok = done.then(|| !step.failed());
            let took_ms = match step.job_ended {
                Some((_, ms)) => Some(ms),
                None if done && !background && is_run(kind) => step.ended.map(|e| {
                    let from = step.run_started.unwrap_or(step.started);
                    e.saturating_duration_since(from).as_millis() as u64
                }),
                None => None,
            };
            let mut targets: Vec<String> = step
                .targets
                .iter()
                .filter(|t| !t.is_empty())
                .cloned()
                .collect();
            if targets.is_empty() && is_code_pure {
                if let Some(h) = &step.code_hint
                    && !h.is_empty()
                {
                    targets.push(h.clone());
                }
            }
            let verb = if is_code_pure {
                "js"
            } else {
                match kind {
                    StepKind::Read => "read",
                    StepKind::Search => "searched",
                    StepKind::Edit => "edited",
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

            // Decide whether to fold into the previous beat.
            let fold = beats.last().is_some_and(|prev| {
                if prev.kind != kind || prev.verb != verb || prev.background != background {
                    return false;
                }
                match kind {
                    // Consecutive successful reads, searches, or edits fold together.
                    StepKind::Read | StepKind::Search | StepKind::Edit => {
                        prev.ok == Some(true) && ok == Some(true)
                    }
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
                // Dedupe targets within a single step (e.g. a code block reading the same file twice).
                let mut deduped = Vec::new();
                for t in targets {
                    if !deduped.contains(&t) {
                        deduped.push(t);
                    }
                }
                beats.push(Beat {
                    kind,
                    verb: verb.to_owned(),
                    targets: deduped,
                    count: 1,
                    ok,
                    failed_count: usize::from(step.failed()),
                    reason,
                    error_hint,
                    diffstat: step.diffstat,
                    took_ms,
                    background,
                    agent: step.agent.clone(),
                    image_path: step.image_path.clone(),
                });
            }
        }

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

/// One entry per target, newest first. With `outcomes`, each carries its latest result, its
/// failure streak and when it last passed.
fn targets(steps: &[&Step], outcomes: bool) -> Vec<Entry> {
    let mut out: Vec<(Entry, bool)> = Vec::new();
    for step in steps {
        let done = !step.live();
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
            "Edited 1 file · ran 2 commands (1 failed) · read 2 files · searched 2 patterns"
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
        assert_eq!(st.summary(), "Ran 4 commands · searched 1 pattern");
        st.steps.push(step("read", "a.rs", Outcome::Failed("not found".into()), t));
        let mut agent = step("agent", "", Outcome::Ok, t);
        agent.agent = Some("act-1".into());
        st.steps.push(agent);
        assert_eq!(
            st.summary(),
            "Read 1 file (1 failed) · ran 4 commands · searched 1 pattern · started 1 agent"
        );
        let named = st.summary_named(&|id| (id == "act-1").then(|| "agent-1".to_owned()));
        assert!(named.ends_with("started agent-1"), "{named}");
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
        assert_eq!(st.summary(), "Ran 1 command (1 failed)");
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
        assert_eq!(capped.beats[2].verb, "ran");
        assert_eq!(capped.beats[2].ok, Some(true));
    }
}
