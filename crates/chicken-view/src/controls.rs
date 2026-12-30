//! What the user has asked for that hasn't happened yet: queued messages and a pending effort
//! change. Frontends show both near the composer until the engine confirms them.
use chicken_core::types::AgentEvent;

/// When a queued message reaches the model.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueKind {
    /// Joins the running turn at its next tool boundary.
    Steer,
    /// Sent as its own turn after this one.
    NextTurn,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Queued {
    pub kind: QueueKind,
    pub text: String,
    /// The original composer buffer, with atomic chip markers, for Up or interruption.
    draft: Option<String>,
    /// Reuse the composer's thumbnails when the engine acknowledges delivery.
    images: Vec<crate::ImageRef>,
}

/// Messages typed during a turn, oldest first, until they are sent or taken back.
#[derive(Clone, Debug, Default)]
pub struct Queue {
    pub items: Vec<Queued>,
}

impl Queue {
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn push(&mut self, kind: QueueKind, text: impl Into<String>) {
        self.items.push(Queued {
            kind,
            text: text.into(),
            draft: None,
            images: Vec::new(),
        });
    }

    pub fn push_steer(&mut self, text: String, draft: String, images: Vec<crate::ImageRef>) {
        self.items.push(Queued {
            kind: QueueKind::Steer,
            text,
            draft: Some(draft),
            images,
        });
    }

    pub fn push_next_turn(&mut self, text: String, draft: String) {
        self.items.push(Queued {
            kind: QueueKind::NextTurn,
            text,
            draft: Some(draft),
            images: Vec::new(),
        });
    }

    /// `SteerInjected` carries every steer sent at once, joined by blank lines: drop those from
    /// the front and return each delivered steer with its images so the timeline keeps separate
    /// steers distinct. A steer queued after the engine took the batch stays.
    pub fn apply(&mut self, ev: &AgentEvent) -> Vec<(String, Vec<crate::ImageRef>)> {
        let AgentEvent::SteerInjected { text } = ev else { return Vec::new() };
        // Remove only a matching prefix of the steers, skipping interleaved next-turn items.
        let mut remaining = Some(text.as_str());
        let mut delivered: Vec<_> = self
            .items
            .extract_if(.., |q| {
                if q.kind != QueueKind::Steer {
                    return false;
                }
                let Some(s) = remaining else {
                    return false;
                };
                let Some(after) = s.strip_prefix(q.text.as_str()) else {
                    return false;
                };
                if after.is_empty() {
                    remaining = None;
                    true
                } else if let Some(rest) = after.strip_prefix("\n\n") {
                    remaining = Some(rest);
                    true
                } else {
                    false
                }
            })
            .map(|q| (q.text, q.images))
            .collect();
        if let Some(leftover) = remaining.filter(|s| !s.is_empty()) {
            delivered.push((leftover.to_owned(), Vec::new()));
        }
        delivered
    }

    /// An earlier batch may already be in flight, even with identical labels. Take
    /// drafts from the back, then put them back in submission order for editing.
    pub fn remove_steers(&mut self, taken: &[String]) -> Vec<String> {
        let mut drafts = Vec::new();
        for t in taken.iter().rev() {
            let draft = self
                .items
                .iter()
                .rposition(|q| q.kind == QueueKind::Steer && q.text == *t)
                .and_then(|i| self.items.remove(i).draft);
            drafts.push(draft.unwrap_or_else(|| crate::draft::sanitize(t)));
        }
        drafts.reverse();
        drafts
    }

    /// The turn is over: no steer can still be waiting for it.
    pub fn clear_steers(&mut self) {
        self.items.retain(|q| q.kind != QueueKind::Steer);
    }

    /// Pop the oldest next-turn message's raw draft to run as the next turn.
    pub fn pop_next_turn_front(&mut self) -> Option<String> {
        let i = self.items.iter().position(|q| q.kind == QueueKind::NextTurn)?;
        let q = self.items.remove(i);
        Some(q.draft.unwrap_or(q.text))
    }

    /// Pop the newest next-turn message's raw draft (Up-arrow restore).
    pub fn pop_next_turn_back(&mut self) -> Option<String> {
        let i = self.items.iter().rposition(|q| q.kind == QueueKind::NextTurn)?;
        let q = self.items.remove(i);
        Some(q.draft.unwrap_or(q.text))
    }

    /// Drain all queued next-turn raw drafts in submission order (e.g. on interruption).
    pub fn drain_next_turn(&mut self) -> Vec<String> {
        self.items
            .extract_if(.., |q| q.kind == QueueKind::NextTurn)
            .map(|q| q.draft.unwrap_or(q.text))
            .collect()
    }
}

/// A setting as the frontend shows it: what the last request used, and where it is going if
/// that changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shown<T> {
    Settled(T),
    /// Changed since the last request; takes effect with the next one.
    Pending { from: T, to: T },
}

/// `requested` is what the engine will send next; `applied` what it last reported sending
/// (`SettingsApplied`), or before any request, `initial`, what the thread started with.
pub fn shown<T: PartialEq>(requested: T, applied: Option<T>, initial: T) -> Shown<T> {
    let from = applied.unwrap_or(initial);
    if from == requested {
        Shown::Settled(requested)
    } else {
        Shown::Pending {
            from,
            to: requested,
        }
    }
}

/// How the fast-mode label reads: nothing when off, `fast` when on, and while a change waits
/// for the next request, where it is going (`fast…` / `fast off…`) rather than `off → fast`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FastLabel {
    /// On and carried by the last request: shown in the accent colour.
    On,
    /// Turned on; the next request will carry it.
    TurningOn,
    /// Turned off; the last request still used it.
    TurningOff,
}

impl FastLabel {
    pub fn from_shown(shown: Shown<bool>) -> Option<Self> {
        match shown {
            Shown::Settled(false) => None,
            Shown::Settled(true) => Some(Self::On),
            Shown::Pending { to: true, .. } => Some(Self::TurningOn),
            Shown::Pending { to: false, .. } => Some(Self::TurningOff),
        }
    }

    pub fn text(self) -> &'static str {
        match self {
            Self::On => "fast",
            Self::TurningOn => crate::tuning::FAST_PENDING_ON,
            Self::TurningOff => crate::tuning::FAST_PENDING_OFF,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Session;
    use chicken_core::types::{ReasoningEffort, ReasoningSummaryMode};
    use ReasoningEffort::*;

    fn applied(effort: ReasoningEffort) -> AgentEvent {
        applied_with(effort, false)
    }

    fn applied_with(effort: ReasoningEffort, fast: bool) -> AgentEvent {
        AgentEvent::SettingsApplied {
            effort,
            summary_mode: ReasoningSummaryMode::Auto,
            fast,
        }
    }

    #[test]
    fn fast_is_pending_both_ways_until_applied() {
        let mut s = Session::new();
        let fast = |s: &Session| s.applied.map(|a| a.fast);
        assert_eq!(shown(false, fast(&s), false), Shown::Settled(false));
        // /fast before any request.
        assert_eq!(
            shown(true, fast(&s), false),
            Shown::Pending { from: false, to: true }
        );
        s.apply(&applied_with(High, true));
        assert_eq!(shown(true, fast(&s), false), Shown::Settled(true));
        // /fast again mid-turn: pending off until the next request.
        assert_eq!(
            shown(false, fast(&s), false),
            Shown::Pending { from: true, to: false }
        );
        s.apply(&applied_with(High, false));
        assert_eq!(shown(false, fast(&s), false), Shown::Settled(false));
    }

    #[test]
    fn fast_label_says_where_it_is_going() {
        let label = |requested, applied| FastLabel::from_shown(shown(requested, applied, false));
        assert_eq!(label(false, None), None);
        assert_eq!(label(false, Some(false)), None);
        assert_eq!(label(true, Some(true)), Some(FastLabel::On));
        assert_eq!(label(true, None), Some(FastLabel::TurningOn));
        assert_eq!(label(false, Some(true)), Some(FastLabel::TurningOff));
        assert_eq!(FastLabel::On.text(), "fast");
        assert_eq!(FastLabel::TurningOn.text(), "fast…");
        assert_eq!(FastLabel::TurningOff.text(), "fast off…");
        // Never the old `off → fast` reading.
        for l in [FastLabel::On, FastLabel::TurningOn, FastLabel::TurningOff] {
            assert!(!l.text().contains('→') && !l.text().starts_with("off"));
        }
    }

    #[test]
    fn effort_is_pending_until_a_request_carries_it() {
        let mut s = Session::new();
        let applied_effort = |s: &Session| s.applied.map(|a| a.effort);
        assert_eq!(shown(High, applied_effort(&s), High), Shown::Settled(High));
        // Changed before any request.
        assert_eq!(
            shown(Xhigh, applied_effort(&s), High),
            Shown::Pending { from: High, to: Xhigh }
        );
        s.apply(&applied(Xhigh));
        assert_eq!(shown(Xhigh, applied_effort(&s), High), Shown::Settled(Xhigh));
        // Changed mid-turn, then cycled back before the next request: nothing pending.
        assert_eq!(
            shown(Max, applied_effort(&s), High),
            Shown::Pending { from: Xhigh, to: Max }
        );
        assert_eq!(shown(Xhigh, applied_effort(&s), High), Shown::Settled(Xhigh));
        s.apply(&applied(Max));
        assert_eq!(shown(Max, applied_effort(&s), High), Shown::Settled(Max));
    }

    #[test]
    fn effort_cycle_wraps() {
        let mut e = High;
        let mut seen = vec![];
        for _ in 0..5 {
            e = e.cycle_next();
            seen.push(e);
        }
        assert_eq!(seen, vec![Xhigh, Max, Low, Medium, High]);
        assert_eq!(ReasoningEffort::API_LEVELS.len(), 5);
    }

    #[test]
    fn injected_steers_leave_the_queue() {
        let mut s = Session::new();
        s.queue.push(QueueKind::Steer, "use rg");
        s.queue.push_next_turn("then write docs".into(), "raw docs".into());
        s.queue.push(QueueKind::Steer, "skip tests\n\nfor now");
        s.apply(&AgentEvent::SteerInjected {
            text: "use rg\n\nskip tests\n\nfor now".into(),
        });
        assert_eq!(
            s.queue.items,
            vec![Queued {
                kind: QueueKind::NextTurn,
                text: "then write docs".into(),
                draft: Some("raw docs".into()),
                images: Vec::new(),
            }]
        );
        assert_eq!(s.queue.pop_next_turn_front().as_deref(), Some("raw docs"));
        assert!(s.queue.is_empty());
    }

    #[test]
    fn a_steer_queued_after_the_batch_stays() {
        let mut s = Session::new();
        s.queue.push(QueueKind::Steer, "a");
        s.queue.push(QueueKind::Steer, "b");
        s.apply(&AgentEvent::SteerInjected { text: "a".into() });
        assert_eq!(s.queue.items.len(), 1);
        assert_eq!(s.queue.items[0].text, "b");
    }

    #[test]
    fn steer_prefix_requires_boundary_and_keeps_unmatched_tail() {
        let mut q = Queue::default();
        q.push(QueueKind::Steer, "check");
        // `"check foo"` does not match queued `"check"` (no `\n\n` boundary).
        let out = q.apply(&AgentEvent::SteerInjected { text: "check foo".into() });
        assert_eq!(q.items.len(), 1);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].0, "check foo");
        // Matching `"check"` plus an extra unmatched steer preserves both.
        let out = q.apply(&AgentEvent::SteerInjected { text: "check\n\nextra".into() });
        assert!(q.is_empty());
        assert_eq!(out.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>(), ["check", "extra"]);
    }

    #[test]
    fn taking_back_a_steer_restores_chips_and_delivery_shows_images_once() {
        let mut composer = crate::draft::Composer::default();
        let image = composer.add_image("src.png".into(), "copy.png".into(), "image/png");
        let audio = composer.add_audio("note.wav".into(), 1000, 128);
        composer.draft.insert_chip(image);
        composer.draft.insert_chip(audio);
        let raw = composer.take();
        let text = composer.expand(&raw);
        let shown = crate::ImageRef {
            label: "[Image #1]".into(),
            path: "src.png".into(),
            link: "copy.png".into(),
            data_base64: None,
        };
        let mut s = Session::new();
        s.queue.push_steer(text.clone(), raw.clone(), vec![shown.clone()]);
        let drafts = s.queue.remove_steers(std::slice::from_ref(&text));
        assert!(s.queue.is_empty());
        assert_eq!(composer.images_in(&drafts[0]).len(), 1);
        assert_eq!(composer.audio_in(&drafts[0]).len(), 1);

        s.queue.push_steer(text.clone(), raw, vec![shown.clone()]);
        s.queue.push(QueueKind::NextTurn, "later");
        s.apply(&AgentEvent::SteerInjected { text });
        assert_eq!(s.queue.items.len(), 1);
        assert_eq!(s.queue.items[0].text, "later");
        assert_eq!(s.items.len(), 2);
        assert!(matches!(&s.items[1].block, crate::Block::Image(img) if img == &shown));
    }

    #[test]
    fn taken_back_and_finished_turns_clear_steers() {
        let mut q = Queue::default();
        q.push(QueueKind::Steer, "a");
        q.push(QueueKind::NextTurn, "later");
        q.push(QueueKind::Steer, "b");
        q.remove_steers(&["b".into()]);
        assert_eq!(q.items.len(), 2);
        q.clear_steers();
        assert_eq!(q.items.len(), 1);
        assert_eq!(q.drain_next_turn(), vec!["later"]);
        assert!(q.is_empty());
    }
}
