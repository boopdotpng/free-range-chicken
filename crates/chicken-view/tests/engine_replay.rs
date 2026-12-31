//! Reduce a real engine run (scripted model, real tools, real QuickJS, real subagent) and check
//! the timeline a frontend would show. Events are round-tripped through JSON, as a recorded
//! fixture would be.
use chicken_core::engine::{Engine, EngineOptions};
use chicken_core::testing::{ScriptedModel, call, code, text};
use chicken_core::types::AgentEvent;
use chicken_view::activity::StepKind;
use chicken_view::{AgentStatus, Block, Session};
use serde_json::json;
use std::sync::Arc;

#[tokio::test]
async fn resume_keeps_wakeups_for_the_model_but_only_shows_the_human_copy() {
    use chicken_core::broker::JobNotification;
    use chicken_core::engine::Wakeup;
    use chicken_core::types::HistoryItem;

    let tmp = tempfile::tempdir().unwrap();
    let model = ScriptedModel::new(vec![vec![text("Investigating.")], vec![text("Done.")]]);
    let options = || {
        let mut opts = EngineOptions::new(tmp.path().to_owned(), Arc::new(model.clone()));
        opts.home = tmp.path().join("state");
        opts.connect_mcp = false;
        opts
    };
    let wake = Wakeup {
        jobs: vec![JobNotification {
            job_id: "job_13".into(),
            run_id: None,
            command: "cargo test".into(),
            exit_code: Some(101),
            duration_ms: 9800,
            tail: "[stderr] test failed".into(),
            log_path: "/tmp/logs/job_13.log".into(),
        }],
        inbox: vec![],
        loops: vec![],
    };
    // Pasting a notification to ask about it is different from the engine delivering it.
    let pasted = wake.text();
    let (mut engine, _, _) = Engine::new(options()).await.unwrap();
    engine.run_turn(&pasted, vec![]).await.unwrap();
    engine.run_wakeup_turn(&wake).await.unwrap();
    let mut opts = options();
    opts.resume_session = Some(engine.session_id().await);
    drop(engine);
    let (resumed, _, _) = Engine::new(opts).await.unwrap();
    let inputs: Vec<_> = resumed.history().iter()
        .filter(|i| matches!(i, HistoryItem::User { .. }))
        .map(HistoryItem::to_wire_value)
        .collect();
    assert_eq!(inputs.len(), 2);
    assert_eq!(inputs[0], inputs[1]);
    assert_eq!(inputs[1]["content"][0]["text"], pasted);
    let mut session = Session::new();
    session.restore(resumed.history());
    assert_eq!(session.items.len(), 3);
    assert!(matches!(&session.items[0].block, Block::User(t) if t == &pasted));
    assert!(matches!(&session.items[2].block, Block::Assistant(t, _) if t == "Done."));
}

#[tokio::test]
async fn real_run_reduces_to_the_expected_timeline() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().canonicalize().unwrap().join("workspace");
    std::fs::create_dir(&dir).unwrap();
    std::fs::write(dir.join("a.txt"), "alpha\n").unwrap();
    std::fs::write(dir.join("b.txt"), "beta\n").unwrap();
    let model = ScriptedModel::new(vec![
        vec![
            text("Reading both files. "),
            call("read", json!({"path": "a.txt"})),
            call("read", json!({"path": "b.txt"})),
            call("bash", json!({"command": "true"})),
            call("bash", json!({"command": "false"})),
        ],
        vec![code("await read('a.txt'); await read('b.txt'); 1")],
        vec![call("agent", json!({"prompt": "Check a.txt"}))],
        // The subagent's two responses.
        vec![call("read", json!({"path": "a.txt"}))],
        vec![text("a.txt says alpha.")],
        vec![text("**All done.**")],
    ]);
    let mut opts = EngineOptions::new(dir.clone(), Arc::new(model));
    opts.home = tmp.path().join("state");
    opts.connect_mcp = false;
    let (mut engine, _handle, mut events) = Engine::new(opts).await.unwrap();
    let report = engine.run_turn("go", vec![]).await.unwrap();
    assert!(!report.cancelled);

    let mut recorded = Vec::new();
    while let Ok(ev) = events.try_recv() {
        recorded.push(serde_json::to_string(&ev).unwrap());
    }
    let mut s = Session::new();
    s.begin_turn(std::time::Instant::now());
    s.push_user("go", vec![]);
    for line in &recorded {
        let ev: AgentEvent = serde_json::from_str(line).unwrap();
        s.apply(&ev);
    }
    s.end_turn(None);

    let shown: Vec<String> = s
        .items
        .iter()
        .map(|i| match &i.block {
            Block::Stretch(st) => format!("[{} steps]", st.steps.len()),
            Block::Assistant(t, _) => format!("A: {t}"),
            Block::User(t) => format!("U: {t}"),
            Block::Status { text, detail, .. } => {
                format!("S: {text} ({})", detail.is_some())
            }
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        shown,
        [
            "U: go",
            "A: Reading both files. ",
            "[6 steps]",
            "S: agent-1 finished (true)",
            "A: **All done.**",
        ]
    );
    let Block::Stretch(st) = &s.items[2].block else { unreachable!() };
    assert_eq!(st.steps.len(), 6, "4 calls, 1 code program, 1 agent");
    assert_eq!(st.steps[4].kind(), StepKind::Read, "the program only read");
    assert!(st.steps.iter().all(|s| !s.live()));
    assert_eq!(st.agents.len(), 1);
    let agent = s.agents.values().next().unwrap();
    assert_eq!(agent.status(), AgentStatus::Idle);
    assert!(agent.session_id.is_some());
    assert!(!agent.name.is_empty());
    let child: Vec<_> = agent
        .session
        .items
        .iter()
        .map(|i| match &i.block {
            Block::Stretch(st) => format!("[{} steps]", st.steps.len()),
            Block::Assistant(t, _) => format!("A: {t}"),
            Block::User(t) => format!("U: {t}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(child, ["U: Check a.txt", "[1 steps]", "A: a.txt says alpha."]);
    assert!(s.applied.is_some());
    assert!(!s.is_running());
}
