//! A stretch: every tool call between two pieces of prose in a turn.
use crate::activity::StepKind;
use crate::tuning::TROUBLE_STREAK;
use std::collections::HashMap;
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
    /// The shell command as typed (first line + `…` if multiline).
    pub command: Option<String>,
    /// Patterns a code program looked for, kept apart from the files it touched.
    pub patterns: Vec<String>,
    /// The subagent this call started.
    pub agent: Option<String>,
    /// The background job this call started, and once it ended, its exit code and run time.
    pub job: Option<String>,
    pub job_ended: Option<(Option<i32>, u64)>,
    /// Line diffstat `(added, removed)` for edits.
    pub diffstat: Option<(usize, usize)>,
    /// Image file path when a `read` step inspected an image (clickable in-stretch).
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
            patterns: Vec::new(),
            agent: None,
            job: None,
            job_ended: None,
            diffstat: None,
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

    /// A shell command, whose exit code is news.
    pub fn is_check(&self) -> bool {
        self.kind() == StepKind::Run && self.tool != "code"
    }

    /// Display targets for `Read`/`Edit` with colliding basenames disambiguated across the stretch.
    pub fn display_targets(&self, path_map: &HashMap<String, String>) -> Vec<String> {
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

/// One settled step formatted for `Ctrl+O` detail expansion.
#[derive(Clone, Debug, PartialEq)]
pub struct Beat {
    pub kind: StepKind,
    pub verb: String,
    pub targets: Vec<String>,
    pub patterns: Vec<String>,
    pub ok: Option<bool>,
    pub reason: Option<String>,
    pub error_hint: Option<String>,
    pub diffstat: Option<(usize, usize)>,
    pub took_ms: Option<u64>,
    pub background: bool,
    pub job: Option<String>,
    pub agent: Option<String>,
    pub image_path: Option<std::path::PathBuf>,
    pub command: Option<String>,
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

    /// Map colliding basenames across all `Read`/`Edit` paths in this stretch.
    pub fn path_map(&self) -> HashMap<String, String> {
        let all: Vec<String> = self
            .steps
            .iter()
            .flat_map(|s| s.paths.iter().cloned())
            .collect();
        crate::activity::disambiguate_paths(&all)
    }

    /// Completed steps in chronological order, one row per step, for `Ctrl+O` expansion.
    pub fn beats(&self) -> Vec<Beat> {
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
            let raw_targets: Vec<String> = if matches!(kind, StepKind::Read | StepKind::Edit) {
                step.display_targets(&path_map)
            } else {
                step.whats().to_vec()
            };
            let mut targets: Vec<String> = raw_targets
                .into_iter()
                .filter(|t| !t.is_empty())
                .collect();
            let patterns: Vec<String> = if kind == StepKind::Search {
                Vec::new()
            } else {
                step.patterns
                    .iter()
                    .filter(|p| !p.is_empty())
                    .cloned()
                    .collect()
            };
            if targets.is_empty()
                && patterns.is_empty()
                && is_code_pure
                && let Some(h) = &step.code_hint
                && !h.is_empty()
            {
                targets.push(h.clone());
            }
            let verb = if is_code_pure {
                "js"
            } else {
                match kind {
                    StepKind::Read => "read",
                    StepKind::Search => "searched",
                    StepKind::Edit => "edited",
                    StepKind::Run | StepKind::Other => "ran",
                    StepKind::Agent => "started",
                    StepKind::Message => "messaged",
                    StepKind::Mcp => "mcp",
                    StepKind::Wait => "waited",
                }
            };
            // Clear stale error hints on earlier failed steps for the same target once it passes.
            if ok == Some(true) && !targets.is_empty() {
                for prev in &mut beats {
                    if prev.ok == Some(false) && prev.targets == targets {
                        prev.error_hint = None;
                    }
                }
            }
            let mut deduped = Vec::new();
            extend_unique(&mut deduped, targets);
            let mut deduped_patterns = Vec::new();
            extend_unique(&mut deduped_patterns, patterns);
            beats.push(Beat {
                kind,
                verb: verb.to_owned(),
                targets: deduped,
                patterns: deduped_patterns,
                ok,
                reason: step.reason().map(str::to_owned),
                error_hint: step.failed().then(|| step.error_hint.clone()).flatten(),
                diffstat: step.diffstat,
                took_ms: step.run_ms(),
                background,
                job: step.job.clone(),
                agent: step.agent.clone(),
                image_path: step.image_path.clone(),
                command: step.command.clone(),
                notes: step.notes.clone(),
            });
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

    /// The model keeps failing: several steps in a row, or the same run target repeatedly.
    pub fn trouble(&self) -> bool {
        if self.fail_streak() >= TROUBLE_STREAK {
            return true;
        }
        let mut streaks: HashMap<&str, (usize, bool)> = HashMap::new();
        for step in self.steps.iter().rev() {
            if step.live() || step.outcome == Outcome::Unknown || !is_run(step.kind()) {
                continue;
            }
            for target in step.targets.iter().filter(|t| !t.is_empty()) {
                let (count, open) = streaks.entry(target.as_str()).or_insert((0, true));
                if *open {
                    if step.failed() {
                        *count += 1;
                        if *count >= TROUBLE_STREAK {
                            return true;
                        }
                    } else {
                        *open = false;
                    }
                }
            }
        }
        false
    }
}

fn extend_unique(dst: &mut Vec<String>, items: impl IntoIterator<Item = String>) {
    for item in items {
        if !dst.contains(&item) {
            dst.push(item);
        }
    }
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
    fn repeated_failures_are_trouble() {
        let t = Instant::now();
        let mut st = Stretch::new(t);
        st.steps.push(step("bash", "test.py", Outcome::Ok, t));
        for _ in 0..4 {
            st.steps.push(step("bash", "test.py", Outcome::Failed("exit 1".into()), t));
            st.steps.push(step("read", "x.py", Outcome::Ok, t));
        }
        assert_eq!(st.fail_streak(), 0);
        assert!(st.trouble());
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
    fn colliding_paths_disambiguate_in_beats() {
        let t = Instant::now();
        let mut st = Stretch::new(t);
        let mut s1 = step("read", "Cargo.toml", Outcome::Ok, t);
        s1.paths.push("Cargo.toml".into());
        let mut s2 = step("read", "Cargo.toml", Outcome::Ok, t);
        s2.paths.push("crates/chicken-view/Cargo.toml".into());
        st.steps.push(s1);
        st.steps.push(s2);
        let beats = st.beats();
        assert_eq!(beats[0].targets, ["Cargo.toml"]);
        assert_eq!(beats[1].targets, ["chicken-view/Cargo.toml"]);
    }
}
