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
            Block::Stretch(st) => format!("[{}]", st.summary()),
            Block::Assistant(t, _) => format!("A: {t}"),
            Block::User(t) => format!("U: {t}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(
        shown,
        [
            "U: go",
            "A: Reading both files. ",
            "[Ran false ✗ exit 1, true · read a.txt, b.txt · started 1 agent]",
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
            Block::Stretch(st) => format!("[{}]", st.summary()),
            Block::Assistant(t, _) => format!("A: {t}"),
            Block::User(t) => format!("U: {t}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(child, ["U: Check a.txt", "[Read a.txt]", "A: a.txt says alpha."]);
    assert!(s.applied.is_some());
    assert!(!s.is_running());
}
