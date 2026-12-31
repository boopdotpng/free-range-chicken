//! Subagent state for the agent list and agent views: statuses, timing, closing and the
//! parent/child message thread.
use chicken_core::types::AgentEvent;
use chicken_view::{AgentStatus, Block, Session};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn ev(v: Value) -> AgentEvent {
    serde_json::from_value(v).expect("valid event")
}

fn sub(aid: &str, inner: Value) -> Value {
    json!({"type": "subagent", "activity_id": aid, "event": inner})
}

fn spawn(s: &mut Session, call: &str, aid: &str, name: &str, now: Instant) {
    for e in [
        json!({"type": "tool_call_started", "call_id": call, "name": "agent"}),
        json!({"type": "tool_activity_started", "activity_id": aid, "call_id": call,
            "category": "agent", "label": "Subagent", "target": "task", "from_code_mode": false}),
        json!({"type": "subagent_spawned", "activity_id": aid, "session_id": format!("s-{aid}"),
            "prompt": format!("task for {name}"), "name": name}),
    ] {
        s.apply_at(&ev(e), now);
    }
}

fn with_agent() -> (Session, Instant) {
    let t0 = Instant::now();
    let mut s = Session::new();
    s.begin_turn(t0);
    spawn(&mut s, "c1", "ag1", "agent-1", t0);
    (s, t0)
}

fn turn_started() -> Value {
    json!({"type": "turn_started", "turn_id": 1})
}

fn turn_done(cancelled: bool) -> Value {
    json!({"type": "turn_finished", "elapsed_ms": 900, "summary": "x", "cancelled": cancelled})
}

fn messages(s: &Session) -> Vec<(String, bool, String)> {
    s.items
        .iter()
        .filter_map(|i| match &i.block {
            Block::Message { peer, outgoing, text } => Some((peer.clone(), *outgoing, text.clone())),
            _ => None,
        })
        .collect()
}

#[test]
fn status_and_elapsed_follow_turns() {
    let (mut s, t0) = with_agent();
    let agent = &s.agents["ag1"];
    assert_eq!(agent.status(), AgentStatus::Idle);
    assert_eq!(agent.elapsed(t0), None, "nothing heard from it yet");

    s.apply_at(&ev(sub("ag1", turn_started())), t0);
    let t1 = t0 + Duration::from_secs(5);
    let agent = &s.agents["ag1"];
    assert_eq!(agent.status(), AgentStatus::Running);
    assert_eq!(agent.status().label(), "running");
    assert_eq!(agent.elapsed(t1), Some(Duration::from_secs(5)));

    s.apply_at(&ev(sub("ag1", turn_done(true))), t1);
    let agent = &s.agents["ag1"];
    assert_eq!(agent.status(), AgentStatus::Stopped);
    assert_eq!(
        agent.elapsed(t1 + Duration::from_secs(60)),
        Some(Duration::from_secs(60)),
        "idle since its last event"
    );

    // A failure clears when a message wakes it for another turn.
    s.find_agent_mut("ag1").unwrap().failed = Some("boom".into());
    assert!(matches!(s.agents["ag1"].status(), AgentStatus::Failed(_)));
    s.apply_at(&ev(sub("ag1", turn_started())), t1);
    assert_eq!(s.agents["ag1"].status(), AgentStatus::Running);
}

#[test]
fn closing_an_agent_closes_its_subagents() {
    let (mut s, t0) = with_agent();
    spawn(&mut s, "c2", "ag3", "agent-3", t0);
    for e in [
        json!({"type": "tool_call_started", "call_id": "k1", "name": "agent"}),
        json!({"type": "tool_activity_started", "activity_id": "ag2", "call_id": "k1",
            "category": "agent", "label": "Subagent", "target": "deeper", "from_code_mode": false}),
        json!({"type": "subagent_spawned", "activity_id": "ag2", "session_id": "s-ag2",
            "prompt": "deeper", "name": "agent-2"}),
    ] {
        s.apply_at(&ev(sub("ag1", e)), t0);
    }
    s.mark_closed("ag1");
    let status: Vec<_> = s
        .all_agents()
        .into_iter()
        .map(|(depth, a)| (depth, a.name.clone(), a.status()))
        .collect();
    assert_eq!(
        status,
        [
            (0, "agent-1".into(), AgentStatus::Closed),
            (1, "agent-2".into(), AgentStatus::Closed),
            (0, "agent-3".into(), AgentStatus::Idle),
        ]
    );
}

#[test]
fn a_parent_message_shows_once_in_the_child() {
    let (mut s, t0) = with_agent();
    s.apply_at(&ev(sub("ag1", turn_started())), t0);
    // The child picks the message up mid-turn before the parent's call reports.
    s.apply_at(
        &ev(sub(
            "ag1",
            json!({"type": "steer_injected", "text": "[message from parent]: also run tests"}),
        )),
        t0,
    );
    let msg = [
        json!({"type": "tool_call_started", "call_id": "m1", "name": "message"}),
        json!({"type": "tool_input_delta", "call_id": "m1",
            "delta": "{\"to\":\"agent-1\",\"text\":\"also run tests\"}"}),
        json!({"type": "tool_activity_started", "activity_id": "ma", "call_id": "m1",
            "category": "agent", "label": "Message", "target": "agent-1", "from_code_mode": false}),
        json!({"type": "tool_activity_finished", "activity_id": "ma", "call_id": "m1",
            "category": "agent", "settled_label": "Messaged agent-1", "detail": "ok",
            "duration_ms": 5, "ok": true, "from_code_mode": false}),
    ];
    for e in msg {
        s.apply_at(&ev(e), t0);
    }
    // A user steer is still a steer.
    s.apply_at(
        &ev(sub("ag1", json!({"type": "steer_injected", "text": "check the logs"}))),
        t0,
    );
    let child = &s.agents["ag1"].session;
    assert_eq!(
        messages(child),
        [("parent".to_owned(), false, "also run tests".to_owned())]
    );
    assert_eq!(
        messages(&s),
        [("agent-1".to_owned(), true, "also run tests".to_owned())]
    );
    assert!(
        child
            .items
            .iter()
            .any(|i| matches!(&i.block, Block::Steer(t) if t == "check the logs"))
    );
}

#[test]
fn bidirectional_message_sent_shows_both_sides_once_including_code_mode() {
    let (mut s, t0) = with_agent();
    s.apply_at(&ev(sub("ag1", turn_started())), t0);
    // Parent sends to child via code() (no direct message tool args, only MessageSent).
    s.apply_at(
        &ev(json!({"type": "message_sent", "to": "agent-1", "text": "leave live.rs to me"})),
        t0,
    );
    // Child replies to parent via code().
    s.apply_at(
        &ev(sub(
            "ag1",
            json!({"type": "message_sent", "to": "parent", "text": "copy that, skipping live.rs"}),
        )),
        t0,
    );
    // Duplicate wakeup delivery does not repeat the child->parent message.
    s.apply_wakeup(&chicken_core::engine::Wakeup {
        jobs: vec![],
        loops: vec![],
        inbox: vec![chicken_core::engine::InboxItem::Message {
            from: "agent-1".into(),
            text: "copy that, skipping live.rs".into(),
        }],
    });
    assert_eq!(
        messages(&s),
        [
            ("agent-1".into(), true, "leave live.rs to me".into()),
            ("agent-1".into(), false, "copy that, skipping live.rs".into()),
        ]
    );
    assert_eq!(
        messages(&s.agents["ag1"].session),
        [
            ("parent".into(), false, "leave live.rs to me".into()),
            ("parent".into(), true, "copy that, skipping live.rs".into()),
        ]
    );
}

#[test]
fn a_user_stop_is_not_a_failure() {
    use chicken_core::engine::{InboxItem, Wakeup};
    let (mut s, t0) = with_agent();
    s.apply_at(&ev(sub("ag1", turn_started())), t0);
    s.apply_at(&ev(sub("ag1", turn_done(true))), t0);
    s.end_turn(None);
    s.apply_wakeup(&Wakeup {
        jobs: vec![],
        loops: vec![],
        inbox: vec![
            InboxItem::Stopped {
                from: "agent-1".into(),
                reason: "the user stopped this subagent".into(),
            },
            InboxItem::Failed {
                from: "agent-2".into(),
                error: "connection interrupted".into(),
            },
        ],
    });
    assert_eq!(s.agents["ag1"].status(), AgentStatus::Stopped);
    let rows: Vec<_> = s
        .items
        .iter()
        .filter_map(|i| match &i.block {
            Block::Status { text, failed, .. } => Some((text.as_str(), *failed)),
            _ => None,
        })
        .collect();
    assert_eq!(
        rows,
        [
            ("agent-1 stopped", false),
            ("agent-2 failed: connection interrupted", true),
        ]
    );
}

#[test]
fn subagent_closed_removes_from_dock_and_restore_subagents_rebuilds_tree() {
    use chicken_core::engine::RestoredSubagent;
    use chicken_core::types::{HistoryItem, UserSource};

    let (mut s, t0) = with_agent();
    assert_eq!(s.all_agents().len(), 1);
    s.apply_at(
        &AgentEvent::SubagentClosed {
            activity_id: "ag1".into(),
        },
        t0,
    );
    assert!(s.all_agents().is_empty(), "SubagentClosed removes agent from dock");

    s.restore_subagents(&[RestoredSubagent {
        activity_id: "resumed-s1".into(),
        session_id: "s1".into(),
        name: "agent-2".into(),
        task: "runtime integration".into(),
        tokens: 12_000,
        history: vec![
            HistoryItem::User {
                source: UserSource::Human,
                text: "runtime integration".into(),
                images: vec![],
                audio: vec![],
                questions: vec![],
            },
            HistoryItem::AssistantMessage {
                id: None,
                phase: Some("final_answer".into()),
                text: "integrated".into(),
            },
        ],
        children: vec![],
    }]);
    let all = s.all_agents();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].1.name, "agent-2");
    assert_eq!(all[0].1.task, "runtime integration");
    assert_eq!(
        all[0].1.session.usage.as_ref().map(|u| u.input_tokens),
        Some(12_000)
    );
    assert!(all[0].1.session.items.iter().any(|i| matches!(&i.block, Block::Assistant(t, _) if t == "integrated")));
}

#[test]
fn agents_control_and_late_turn_finished_never_create_phantom_chicks() {
    use chicken_core::types::ActivityCategory;
    let (mut s, t0) = with_agent();

    // `agents:list` activity shares ActivityCategory::Agent, but is NOT a spawn.
    s.apply_at(
        &AgentEvent::ToolActivityStarted {
            activity_id: "act-list".into(),
            call_id: None,
            category: ActivityCategory::Agent,
            label: "agents:list".into(),
            target: None,
            from_code_mode: true,
        },
        t0,
    );
    assert_eq!(
        s.all_agents().len(),
        1,
        "agents:list must not add a phantom chick to the dock"
    );

    // Compacting a live subagent updates its session_id.
    s.apply_at(
        &AgentEvent::Subagent {
            activity_id: "ag1".into(),
            event: Box::new(AgentEvent::Compacted {
                new_session_id: "s-compacted".into(),
                prev_transcript_path: "/old".into(),
                waited_ms: 10,
                tokens_before: 1000,
                tokens_after: 200,
            }),
        },
        t0,
    );
    assert_eq!(s.agents["ag1"].session_id.as_deref(), Some("s-compacted"));

    // Closing `ag1` followed by a trailing `TurnFinished` must NOT resurrect a ghost chick.
    s.apply_at(
        &AgentEvent::SubagentClosed {
            activity_id: "ag1".into(),
        },
        t0,
    );
    s.apply_at(&ev(sub("ag1", turn_done(true))), t0);
    assert!(
        s.all_agents().is_empty(),
        "late TurnFinished after SubagentClosed must not resurrect a ghost chick"
    );
}
