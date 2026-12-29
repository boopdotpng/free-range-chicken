//! Subagent views: the Ctrl+T list, one agent's live view as a pushed pane, steering it from
//! that pane's composer, and continuing a closed one as its own thread.
use super::{App, Next, Pane};
use crate::ui::Action;
use crate::ui::agents::AgentList;
use chicken_view::{AgentStatus, AgentView, Session, Tone};
use crossterm::event::{KeyCode, KeyEvent};

/// The focused pane, and the main thread's session when the focused pane is not the root.
pub(super) fn focus(stack: &mut [Pane]) -> (&mut Pane, Option<&Session>) {
    let (first, rest) = stack.split_first_mut().expect("root pane");
    match rest.last_mut() {
        Some(pane) => (pane, Some(&first.session)),
        None => (first, None),
    }
}

/// What a pane shows: its own session, or the subagent's it follows.
pub(super) fn shown<'a>(
    own: &'a Session,
    agent: Option<&str>,
    root: Option<&'a Session>,
) -> (&'a Session, &'a Session, Option<&'a AgentView>) {
    let root_session = root.unwrap_or(own);
    let view = agent.and_then(|id| root_session.find_agent(id));
    (view.map_or(own, |a| &a.session), root_session, view)
}

impl App {
    /// The subagent the focused pane follows, if it is an agent view.
    pub(super) fn focused_agent(&self) -> Option<&AgentView> {
        let id = self.stack.last()?.agent.as_deref()?;
        self.stack[0].session.find_agent(id)
    }

    pub(super) fn agent_action(&mut self, action: Action) -> Next {
        self.dirty = true;
        match action {
            Action::OpenAgents => {
                self.reconcile_agents();
                self.overlay = Some(Box::new(AgentList::default()));
            }
            Action::OpenAgent(id) => {
                self.overlay = None;
                self.open_agent(id);
            }
            Action::StopAgent(id) => {
                self.handle.stop_agent(&id);
            }
            Action::CloseAgent(id) => {
                self.handle.close_agent(&id);
                self.stack[0].session.mark_closed(&id);
                self.refresh_agent_title();
            }
            Action::OpenThread(session_id) => {
                if self.stack[0].session.is_running() {
                    self.note(
                        "↳ This thread is working · stop or finish its turn first",
                        Tone::Muted,
                    );
                } else {
                    return Next::OpenThread(session_id);
                }
            }
            _ => {}
        }
        Next::Stay
    }

    /// Push a live view of one subagent (or focus it if it is already open).
    pub(super) fn open_agent(&mut self, id: String) {
        if let Some(i) = self
            .stack
            .iter()
            .position(|p| p.agent.as_deref() == Some(id.as_str()))
        {
            self.stack.truncate(i + 1);
            return;
        }
        let Some(agent) = self.stack[0].session.find_agent(&id) else {
            return;
        };
        let title = composer_title(agent);
        let mut pane = Pane::new(None);
        pane.agent = Some(id);
        pane.composer.title = Some(title);
        self.push(pane);
    }

    /// Enter in an agent view: the user's words go to that subagent, into its running turn
    /// or as a new one if it is idle. A closed agent's view offers its own thread instead.
    pub(super) fn submit_to_agent(&mut self, id: &str, raw: &str) -> Next {
        let text = self.pane().composer.model.expand(raw);
        let status = self.focused_agent().map(AgentView::status);
        if status == Some(AgentStatus::Closed) {
            self.pane().composer.model.set(raw);
            return Next::Stay;
        }
        let running = self.handle.agent_running(id);
        if !self.handle.steer_agent(id, &text) {
            // The engine no longer has it: it ended with its parent.
            self.stack[0].session.mark_closed(id);
            self.pane().composer.model.set(raw);
            self.refresh_agent_title();
            return Next::Stay;
        }
        // A running turn shows the steer when the engine delivers it; an idle agent starts a
        // turn with these words, which no event repeats.
        if !running && let Some(agent) = self.stack[0].session.find_agent_mut(id) {
            agent.session.push_user(&text, Vec::new());
        }
        Next::Stay
    }

    /// Enter on an empty composer in a closed agent's view: continue its thread.
    pub(super) fn closed_agent_enter(&mut self, key: &KeyEvent) -> Option<Next> {
        if key.code != KeyCode::Enter
            || !key.modifiers.is_empty()
            || self.overlay.is_some()
            || !self.stack.last()?.composer.model.draft.text.trim().is_empty()
        {
            return None;
        }
        let agent = self.focused_agent()?;
        if agent.status() != AgentStatus::Closed {
            return None;
        }
        let sid = agent.session_id.clone()?;
        Some(self.agent_action(Action::OpenThread(sid)))
    }

    /// Agents the engine no longer runs (their parent ended, or a handoff dropped them) are
    /// closed.
    pub(super) fn reconcile_agents(&mut self) {
        let live = self.handle.agents();
        let gone: Vec<String> = self.stack[0]
            .session
            .all_agents()
            .into_iter()
            .filter(|(_, a)| {
                a.status() != AgentStatus::Closed
                    && !a.session.is_running()
                    && !a.name.is_empty()
                    && !live.contains(&a.activity_id)
            })
            .map(|(_, a)| a.activity_id.clone())
            .collect();
        for id in gone {
            self.stack[0].session.mark_closed(&id);
        }
        self.refresh_agent_title();
    }

    /// The composer rule of an agent view says what Enter does.
    pub(super) fn refresh_agent_title(&mut self) {
        let title = self.focused_agent().map(composer_title);
        if let Some(title) = title {
            self.pane().composer.title = Some(title);
        }
    }

    /// Any subagent is in a turn (its view animates).
    pub(super) fn agents_running(&self) -> bool {
        self.stack[0]
            .session
            .all_agents()
            .iter()
            .any(|(_, a)| a.session.is_running())
    }
}

fn composer_title(agent: &AgentView) -> String {
    let name = agent.chick_title();
    match agent.status() {
        AgentStatus::Closed if agent.session_id.is_some() => {
            format!("{name} is closed · ↵ open as its own thread")
        }
        AgentStatus::Closed => format!("{name} is closed"),
        _ => format!("to {name} · esc back · ctrl+t flock"),
    }
}
