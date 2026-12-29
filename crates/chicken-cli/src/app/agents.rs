//! Subagent views: the persistent dock under the prompt, switching seamlessly between `main`
//! and any chick chat (caching each chick's pane so drafts & scroll stay intact), steering
//! chicks from their composer, and continuing a closed one as its own thread.
use super::{App, Next, Pane};
use crate::ui::{Action, Cx};
use chicken_view::{AgentStatus, AgentView, Session, Tone};
use crossterm::event::{KeyCode, KeyEvent};
use std::time::Instant;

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
            Action::FocusDock | Action::OpenAgents => {
                self.reconcile_agents();
                if self.stack[0].session.all_agents().is_empty() {
                    self.show_toast("No subagents yet");
                } else {
                    self.focus_dock();
                }
            }
            Action::UnfocusDock => self.dock.unfocus(),
            Action::SelectMain => {
                self.dock.unfocus();
                self.select_main();
            }
            Action::StopMain => {
                self.handle.cancel();
            }
            Action::OpenAgent(id) => {
                self.overlay = None;
                self.dock.unfocus();
                self.open_agent(id);
            }
            Action::StopAgent(id) => {
                self.handle.stop_agent(&id);
            }
            Action::CloseAgent(id) => {
                self.handle.close_agent(&id);
                if self.stack.last().and_then(|p| p.agent.as_deref()) == Some(id.as_str()) {
                    self.select_main();
                }
                self.agent_panes.remove(&id);
                self.stack[0].session.remove_agent(&id);
                if self.stack[0].session.all_agents().is_empty() {
                    self.dock.unfocus();
                }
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

    /// Focus the persistent subagent dock under the prompt.
    fn focus_dock(&mut self) {
        let settings = self.handle.settings();
        let model = self.handle.model();
        let (pane, root_session) = focus(&mut self.stack);
        let (session, root, agent) = shown(&pane.session, pane.agent.as_deref(), root_session);
        let cx = Cx {
            now: Instant::now(),
            session,
            settings,
            model: &model,
            gallery: &self.gallery,
            graphics: self.term.graphics(),
            details: self.details,
            focus: self.focus,
            yolo: self.handle.yolo(),
            dock_focused: true,
            quit_armed: false,
            quit_confirm: None,
            toast: None,
            stash: self.stash.as_slice(),
            reduced_motion: self.reduced_motion,
            screen_height: self.screen_height,
            scrolled: pane.transcript.scroll > 0,
            mouse: self.mouse,
            root,
            agent,
        };
        self.dock.focus(&cx);
    }

    /// Return to `main`, caching any currently open chick pane so its draft and scroll survive.
    pub(super) fn select_main(&mut self) {
        while self.stack.len() > 1 {
            if let Some(pane) = self.stack.pop()
                && let Some(id) = pane.agent.clone()
            {
                self.agent_panes.insert(id, pane);
            }
        }
        self.dirty = true;
    }

    /// Switch to a subagent's live chat pane (reusing its cached pane if previously visited).
    pub(super) fn open_agent(&mut self, id: String) {
        if self.stack.last().and_then(|p| p.agent.as_deref()) == Some(id.as_str()) {
            return;
        }
        let Some(agent) = self.stack[0].session.find_agent(&id) else {
            return;
        };
        let title = composer_title(agent);
        self.select_main();
        let mut pane = self.agent_panes.remove(&id).unwrap_or_else(|| {
            let mut p = Pane::new(None);
            p.agent = Some(id.clone());
            p
        });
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
            || self.dock.focused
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
            .any(|(_, a)| a.status() == AgentStatus::Running)
    }
}

fn composer_title(agent: &AgentView) -> String {
    let name = agent.chick_title();
    match agent.status() {
        AgentStatus::Closed if agent.session_id.is_some() => {
            format!("{name} is closed · ↵ open as its own thread")
        }
        AgentStatus::Closed => format!("{name} is closed"),
        _ => format!("to {name} · ↓ switch chat · esc main"),
    }
}
