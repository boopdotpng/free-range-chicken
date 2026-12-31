//! Reducer tests over event sequences written in the engine's serialized event format.
use chicken_core::engine::{InboxItem, Wakeup};
use chicken_core::types::{AgentEvent, ReasoningEffort};
use chicken_view::activity::StepKind;
use chicken_view::{AgentStatus, Block, NowState, Outcome, Session, Stretch, Tone, Voice};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

fn ev(v: Value) -> AgentEvent {
    serde_json::from_value(v).expect("valid event")
}

fn replay(events: &[Value]) -> Session {
    let mut s = Session::new();
    s.begin_turn(Instant::now());
    for e in events {
        s.apply(&ev(e.clone()));
    }
    s
}

fn restore(history: Value) -> Session {
    let mut s = Session::new();
    s.restore(&serde_json::from_value::<Vec<_>>(history).unwrap());
    s
}

fn call(id: &str, name: &str) -> Value {
    json!({"type": "tool_call_started", "call_id": id, "name": name})
}

fn start(aid: &str, call: &str, cat: &str, target: Option<&str>, code: bool) -> Value {
    json!({"type": "tool_activity_started", "activity_id": aid, "call_id": call,
        "category": cat, "label": "x", "target": target, "from_code_mode": code})
}

fn finish(aid: &str, cat: &str, ok: bool, settled: &str, detail: &str) -> Value {
    json!({"type": "tool_activity_finished", "activity_id": aid, "category": cat,
        "settled_label": settled, "detail": detail, "duration_ms": 1200, "ok": ok,
        "from_code_mode": false})
}

fn text(delta: &str) -> Value {
    json!({"type": "text_delta", "phase": null, "delta": delta})
}

fn done(full: &str) -> Value {
    json!({"type": "text_done", "phase": null, "full": full})
}

fn sub(aid: &str, inner: Value) -> Value {
    json!({"type": "subagent", "activity_id": aid, "event": inner})
}

fn turn_done(cancelled: bool) -> Value {
    json!({"type": "turn_finished", "elapsed_ms": 900, "summary": "x", "cancelled": cancelled})
}

fn describe_stretch(st: &Stretch) -> String {
    st.steps
        .iter()
        .map(|s| {
            let kind = match s.kind() {
                StepKind::Read => "read",
                StepKind::Search => "search",
                StepKind::Run => "run",
                StepKind::Edit => "edit",
                StepKind::Agent => "agent",
                StepKind::Message => "msg",
                StepKind::Mcp => "mcp",
                StepKind::Wait => "wait",
                StepKind::Other => "other",
            };
            let target = s.targets.join(",");
            let suffix = match &s.outcome {
                Outcome::Failed(r) => format!("!{r}"),
                Outcome::Writing => "...".into(),
                _ => String::new(),
            };
            if target.is_empty() {
                format!("{kind}{suffix}")
            } else {
                format!("{kind}({target}){suffix}")
            }
        })
        .collect::<Vec<_>>()
        .join(";")
}

fn labels(s: &Session) -> Vec<String> {
    s.items
        .iter()
        .map(|i| match &i.block {
            Block::Stretch(st) => format!("[{}]", describe_stretch(st)),
            Block::Assistant(t, _) => format!("A: {t}"),
            Block::Thought { text, .. } => format!("T: {text}"),
            Block::User(t) => format!("U: {t}"),
            Block::Steer(t) => format!("S: {t}"),
            Block::Note(t, _) => format!("N: {t}"),
            Block::Status { text, .. } => format!("J: {text}"),
            Block::Job { text, .. } => format!("B: {text}"),
            Block::Message { peer, outgoing, text } => {
                let arrow = if *outgoing { "→" } else { "←" };
                format!("M {arrow} {peer}: {text}")
            }
            Block::Image(i) => format!("I: {}", i.label),
            Block::Divider { text, .. } => format!("D: {text}"),
            Block::Question { entries, outcome } => match outcome {
                chicken_view::QuestionOutcome::Skipped => "Q: skipped".to_owned(),
                chicken_view::QuestionOutcome::TimedOut => "Q: unanswered".to_owned(),
                chicken_view::QuestionOutcome::Answered => {
                    let s = entries
                        .iter()
                        .map(|e| {
                            let k = e.header.as_deref().unwrap_or(&e.question);
                            format!("{k}={}", e.answer)
                        })
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("Q: {s}")
                }
            },
            Block::Shell { command, exit_code, interrupted, .. } => {
                if *interrupted {
                    format!("!: {command} (interrupted)")
                } else {
                    format!("!: {command} (exit {:?})", exit_code)
                }
            }
        })
        .collect()
}

fn stretch(s: &Session, i: usize) -> &Stretch {
    match &s.items[i].block {
        Block::Stretch(st) => st,
        other => panic!("item {i} is {other:?}"),
    }
}

#[test]
fn calls_between_prose_form_one_stretch_matched_by_call_id() {
    // Calls announced together; activities arrive in a different order.
    let s = replay(&[
        text("Looking. "),
        call("c1", "bash"),
        call("c2", "read"),
        start("a2", "c2", "read", Some("/x/src/lib.rs"), false),
        start("a1", "c1", "bash", Some("cargo test -p x"), false),
        finish("a2", "read", true, "Read src/lib.rs", ""),
        finish("a1", "bash", false, "`cargo test -p x` exited 101", "boom"),
        json!({"type": "usage_updated", "usage": {"input_tokens": 10, "cached_input_tokens": 0,
            "output_tokens": 5, "reasoning_output_tokens": 0, "total_tokens": 15},
            "cache_drop_warning": null}),
        // A back-to-back response without prose joins the same stretch.
        call("c3", "bash"),
        start("a3", "c3", "bash", Some("rg -n foo"), false),
        finish("a3", "bash", true, "Ran", ""),
        text("Found it. "),
        call("c4", "edit"),
    ]);
    assert_eq!(
        labels(&s),
        [
            "A: Looking. ",
            "[run(cargo test -p x)!exit 101;read(lib.rs);run(rg -n foo)]",
            "A: Found it. ",
            "[edit...]"
        ]
    );
    let st = stretch(&s, 1);
    assert!(!st.live(), "prose closed it");
    assert_eq!(st.steps[0].targets, ["cargo test -p x"]);
    assert_eq!(st.steps[0].reason(), Some("exit 101"));
    assert_eq!(st.steps[1].targets, ["lib.rs"]);
    assert_eq!(st.steps[2].kind(), StepKind::Run, "commands are not parsed");
    assert!(stretch(&s, 3).live());
    assert_eq!(stretch(&s, 3).steps[0].outcome, Outcome::Writing);
}

#[test]
fn code_programs_are_one_step_of_their_main_kind() {
    let s = replay(&[
        call("p1", "code"),
        start("n1", "p1", "read", Some("a.rs"), true),
        start("n2", "p1", "read", Some("b.rs"), true),
        start("n3", "p1", "search", Some("TODO"), true),
        finish("n1", "read", true, "Read a.rs", ""),
        json!({"type": "code_block_executed", "code": "await read('a.rs')",
            "output_preview": "", "duration_ms": 5, "ok": true}),
    ]);
    let st = stretch(&s, 0);
    assert_eq!(st.steps.len(), 1);
    assert_eq!(st.steps[0].kind(), StepKind::Read);
    assert_eq!(st.steps[0].outcome, Outcome::Ok);
    assert_eq!(
        st.steps[0].notes,
        ["Read a.rs"]
    );
    assert_eq!(st.steps[0].targets, ["a.rs", "b.rs"]);
    assert_eq!(st.steps[0].patterns, ["TODO"]);
}

#[test]
fn streaming_tool_targets_refine_and_execution_replaces_drafting() {
    let delta = |id: &str, text: &str| {
        json!({"type": "tool_input_delta", "call_id": id, "delta": text})
    };
    let mut s = replay(&[
        call("p", "code"),
        delta("p", "cons"),
        delta("p", "t entries = await read('.')\n"),
        delta("p", &"x".repeat(2048)),
    ]);
    let step = stretch(&s, 0).current().unwrap();
    // Streaming code peeks its first substantive line live while writing.
    assert_eq!(
        step.preview_target.as_deref(),
        Some("const entries = await read('.')")
    );
    assert_eq!(step.outcome, Outcome::Writing);
    s.apply(&ev(start("n", "p", "read", Some("a.rs"), true)));
    assert_eq!(stretch(&s, 0).current().unwrap().outcome, Outcome::Running);

    // Commands are never parsed while streaming.
    let s = replay(&[call("c", "bash"), delta("c", r#"{"command":"cat > src/a.rs"}"#)]);
    let step = stretch(&s, 0).current().unwrap();
    assert_eq!(step.kind(), StepKind::Run);
    assert_eq!(step.preview_target.as_deref(), Some("cat > src/a.rs"));
}

#[test]
fn prose_commits_by_sentence_and_flushes_before_tools() {
    let mut s = Session::new();
    let t0 = Instant::now();
    s.begin_turn(t0);
    s.apply_at(&ev(text("Checking the wor")), t0);
    assert!(s.turn.as_ref().unwrap().streaming(t0));
    assert_eq!(labels(&s), ["A: Checking the "], "only the partial word is held");
    let first = s.prose_rev().unwrap();
    s.apply_at(&ev(text("kspace. Then")), t0);
    assert_eq!(labels(&s), ["A: Checking the workspace. "]);
    let second = s.prose_rev().unwrap();
    assert_ne!(first, second);
    s.apply_at(&ev(text(" more words")), t0);
    assert_eq!(s.prose_rev(), Some(second));
    assert!(s.deadline().is_some());
    assert!(s.tick(t0 + Duration::from_secs(3)));
    assert_ne!(s.prose_rev(), Some(second));
    assert_eq!(labels(&s), ["A: Checking the workspace. Then more "]);
    s.apply_at(&ev(call("c1", "read")), t0);
    assert_eq!(s.items.len(), 2);
    assert!(labels(&s)[0].ends_with("more words"));
    s.apply_at(&ev(done("Whole message.")), t0);
    assert_eq!(labels(&s)[2], "A: Whole message.");
    assert!(
        s.items.iter().all(|i| i.gap),
        "every block is separated by a blank line"
    );
}

#[test]
fn turn_tracks_liveness_stall_and_now_step_instead_of_phases() {
    let mut s = Session::new();
    let t0 = Instant::now();
    s.begin_turn(t0);
    s.apply_at(&ev(json!({"type": "model_request_started", "model_call": 1})), t0);
    assert!(!s.turn.as_ref().unwrap().alive(t0));
    assert_eq!(s.turn.as_ref().unwrap().stall_secs(t0 + Duration::from_secs(24)), None);
    assert_eq!(s.turn.as_ref().unwrap().stall_secs(t0 + Duration::from_secs(25)), Some(25));
    let t1 = t0 + Duration::from_secs(26);
    s.apply_at(&ev(call("c1", "bash")), t1);
    s.apply_at(&ev(json!({"type": "tool_input_delta", "call_id": "c1", "delta": r#"{"command":"cargo test"#})), t1);
    assert!(s.turn.as_ref().unwrap().alive(t1));
    let ns = s.turn.as_ref().unwrap().now_step.as_ref().unwrap();
    assert_eq!(ns.text, "cargo test");
    assert_eq!(ns.state, NowState::Streaming);

    // Cache drop warnings stay silent in the transcript UI.
    s.apply_at(
        &AgentEvent::UsageUpdated {
            usage: chicken_core::types::TokenUsage {
                input_tokens: 2000,
                cached_input_tokens: 1500,
                output_tokens: 10,
                ..Default::default()
            },
            model: None,
            fast: None,
            cache_drop_warning: Some(
                "KV cache drop: expected ~2000 cached, got 1500 (dropped 500 tok)".into(),
            ),
        },
        t1,
    );
    assert!(
        !labels(&s).iter().any(|l| l.contains("KV cache drop")),
        "cache drop alerts should not interrupt the transcript: {:?}",
        labels(&s)
    );
}

#[test]
fn steers_settings_and_endings() {
    let mut s = replay(&[
        json!({"type": "settings_applied", "effort": "xhigh", "summary_mode": "auto", "fast": false}),
        call("c1", "read"),
        json!({"type": "steer_injected", "text": "check tests too"}),
        turn_done(false),
    ]);
    assert_eq!(s.applied.unwrap().effort, ReasoningEffort::Xhigh);
    assert!(!s.is_running());
    assert_eq!(
        labels(&s),
        ["[read...]", "S: check tests too"],
        "no receipt"
    );
    s.begin_turn(Instant::now());
    s.end_turn(Some("network down".into()));
    assert_eq!(labels(&s).last().unwrap(), "N: ! network down");
}

#[test]
fn interrupted_turn_marks_open_steps() {
    let s = replay(&[
        call("c1", "bash"),
        start("a1", "c1", "bash", Some("sleep 9"), false),
        turn_done(true),
    ]);
    assert_eq!(
        labels(&s),
        ["[run(sleep 9)!interrupted]", "N: Interrupted"]
    );
    assert_eq!(stretch(&s, 0).steps[0].reason(), Some("interrupted"));
    assert!(matches!(s.items[1].block, Block::Note(_, Tone::Muted)));
}

#[test]
fn subagents_are_full_nested_sessions() {
    let s = replay(&[
        call("c1", "agent"),
        json!({"type": "tool_activity_started", "activity_id": "ag1", "call_id": "c1",
            "category": "agent", "label": "Subagent", "target": "Find the flaky test",
            "from_code_mode": false}),
        json!({"type": "subagent_spawned", "activity_id": "ag1", "session_id": "child-1",
            "prompt": "Find the flaky test\nin crates/", "name": "agent-1"}),
        sub("ag1", json!({"type": "turn_started", "turn_id": 1})),
        sub("ag1", call("k1", "read")),
        sub("ag1", start("ka", "k1", "read", Some("/x/tests/a.rs"), false)),
        sub("ag1", text("Found it. ")),
        sub("ag1", call("k2", "agent")),
        sub("ag1", start("ag2", "k2", "agent", Some("Dig deeper"), false)),
        sub(
            "ag1",
            json!({"type": "subagent_spawned", "activity_id": "ag2",
            "session_id": "child-2", "prompt": "Dig deeper", "name": "agent-2"}),
        ),
        sub("ag1", sub("ag2", json!({"type": "turn_started", "turn_id": 1}))),
        sub("ag1", sub("ag2", call("g1", "bash"))),
        sub(
            "ag1",
            sub(
                "ag2",
                json!({"type": "background_job_started", "job_id": "job-1",
            "command": "sleep 9", "log_path": "/tmp/l"}),
            ),
        ),
    ]);
    assert_eq!(stretch(&s, 0).agents, ["ag1"]);
    let agent = &s.agents["ag1"];
    assert_eq!(agent.session_id.as_deref(), Some("child-1"));
    assert_eq!(agent.status(), AgentStatus::Running);
    assert_eq!(agent.title(), "agent-1");
    assert_eq!(agent.steps(), 2);
    assert_eq!(agent.doing().as_deref(), Some("Dig deeper"));
    assert_eq!(
        labels(&agent.session),
        [
            "U: Find the flaky test\nin crates/",
            "[read(a.rs)]",
            "A: Found it. ",
            "[agent]"
        ]
    );
    let all: Vec<_> = s
        .all_agents()
        .iter()
        .map(|(d, a)| (*d, a.title()))
        .collect();
    assert_eq!(all, [(0, "agent-1".into()), (1, "agent-2".into())]);
    let grandchild = s.find_agent("ag2").unwrap();
    assert_eq!(grandchild.session_id.as_deref(), Some("child-2"));
    assert_eq!(grandchild.doing(), None);
    // Background commands surface at every level up to the main thread.
    assert_eq!(s.jobs.len(), 1);
    assert_eq!(agent.session.jobs.len(), 1);
}

#[test]
fn agent_status_follows_the_child_and_the_parent_call() {
    let spawned = |aid: &str, name: &str| {
        json!({"type": "subagent_spawned", "activity_id": aid, "session_id": "s",
            "prompt": "p", "name": name})
    };
    let mut s = replay(&[
        call("c1", "agent"),
        start("ag1", "c1", "agent", Some("a"), false),
        spawned("ag1", "agent-1"),
        sub("ag1", json!({"type": "turn_started", "turn_id": 1})),
        sub("ag1", turn_done(false)),
        finish("ag1", "agent", true, "Subagent done: a", "result"),
        call("c2", "agent"),
        start("ag2", "c2", "agent", Some("b"), false),
        spawned("ag2", "agent-2"),
        sub("ag2", json!({"type": "turn_started", "turn_id": 1})),
        sub("ag2", turn_done(true)),
        finish(
            "ag2",
            "agent",
            false,
            "Subagent failed: b",
            "the user stopped this subagent",
        ),
        call("c3", "agent"),
        start("ag3", "c3", "agent", Some("c"), false),
        spawned("ag3", "agent-3"),
        finish("ag3", "agent", false, "Subagent failed: c", "model exploded"),
        // A background agent: the call returns at once while the child keeps working.
        call("c4", "agent"),
        start("ag4", "c4", "agent", Some("d"), false),
        spawned("ag4", "agent-4"),
        finish("ag4", "agent", true, "Subagent done: d", "Started agent-4"),
        sub("ag4", json!({"type": "turn_started", "turn_id": 1})),
    ]);
    let status: Vec<_> = s.agents.values().map(|a| a.status()).collect();
    assert_eq!(
        status,
        [
            AgentStatus::Idle,
            AgentStatus::Stopped,
            AgentStatus::Failed("model exploded".into()),
            AgentStatus::Running
        ]
    );
    s.mark_closed("ag1");
    assert_eq!(s.agents["ag1"].status(), AgentStatus::Closed);
}

#[test]
fn messages_flow_both_ways() {
    let msg = |id: &str, aid: &str, to: &str, text: &str| {
        let mut sent = finish(aid, "agent", true, &format!("Messaged {to}"), "ok");
        sent["call_id"] = json!(id);
        [
            call(id, "message"),
            json!({"type": "tool_input_delta", "call_id": id, "delta": format!("{{\"to\":\"{to}\",")}),
            json!({"type": "tool_input_delta", "call_id": id, "delta": format!("\"text\":\"{text}\"}}")}),
            json!({"type": "tool_activity_started", "activity_id": aid, "call_id": id,
                "category": "agent", "label": "Message", "target": to, "from_code_mode": false}),
            sent,
        ]
    };
    let mut events = vec![
        call("c1", "agent"),
        start("ag1", "c1", "agent", Some("watch"), false),
        json!({"type": "subagent_spawned", "activity_id": "ag1", "session_id": "s",
            "prompt": "watch the build", "name": "agent-1"}),
        finish("ag1", "agent", true, "Subagent done", "Started agent-1"),
        text("Asking it. "),
    ];
    events.extend(msg("m1", "ma", "agent-1", "also run tests"));
    let reply = msg("k1", "kma", "parent", "tests pass");
    events.extend(reply.into_iter().map(|e| sub("ag1", e)));
    let mut s = replay(&events);
    let l = labels(&s);
    assert_eq!(l[2], "[msg(agent-1)]");
    assert_eq!(l[3], "M → agent-1: also run tests");
    assert_eq!(l[4], "M ← agent-1: tests pass");
    assert_eq!(stretch(&s, 2).steps[0].targets, ["agent-1"]);
    let child = &s.agents["ag1"].session;
    assert_eq!(
        labels(child),
        [
            "U: watch the build",
            "M ← parent: also run tests",
            "[msg(parent)]",
            "M → parent: tests pass",
        ]
    );
    // Inbox mail already shown isn't repeated; reports and failures add rows.
    s.apply_wakeup(&Wakeup {
        jobs: vec![],
        loops: vec![],
        inbox: vec![
            InboxItem::Message {
                from: "agent-1".into(),
                text: "tests pass".into(),
            },
            InboxItem::Failed {
                from: "agent-1".into(),
                error: "boom".into(),
            },
        ],
    });
    assert_eq!(labels(&s).len(), 6);
    assert_eq!(labels(&s)[5], "J: agent-1 failed: boom");
    assert!(matches!(s.agents["ag1"].status(), AgentStatus::Failed(_)));
}

#[test]
fn jobs_errors_and_warnings() {
    let s = replay(&[
        call("c1", "bash"),
        json!({"type": "background_job_started", "job_id": "j1", "command": "sleep 3",
            "log_path": "/tmp/j1"}),
        json!({"type": "background_job_completed", "job_id": "j1", "command": "sleep 3",
            "exit_code": 0, "duration_ms": 3000}),
        json!({"type": "error", "message": "model request failed"}),
    ]);
    assert!(s.jobs.is_empty());
    assert_eq!(stretch(&s, 0).jobs, ["j1"]);
    // The completion joins the stretch that started it; no row of its own.
    assert_eq!(labels(&s)[1..], ["N: ! model request failed"]);
    let step = &stretch(&s, 0).steps[0];
    assert_eq!((step.job.as_deref(), step.job_ended), (Some("j1"), Some((Some(0), 3000))));
    assert!(matches!(s.items[1].block, Block::Note(_, Tone::Error)));
}

#[test]
fn restore_rebuilds_stretches_with_targets() {
    let history: Vec<chicken_core::types::HistoryItem> = serde_json::from_value(json!([
        {"kind": "user", "text": "look", "images": [
            {"path": "/s/a.png", "mime_type": "image/png", "data_base64": "", "label": "Image #1"}]},
        {"kind": "tool_call", "id": "fc_1", "call_id": "c1", "name": "read", "is_custom": false,
            "arguments": "{\"path\":\"src/main.rs\"}"},
        {"kind": "tool_call", "id": "fc_2", "call_id": "c2", "name": "bash", "is_custom": false,
            "arguments": "{\"command\":\"python3 bench.py\"}"},
        {"kind": "tool_output", "call_id": "c1", "is_custom": false, "output": "x", "images": []},
        {"kind": "assistant_message", "text": "Done."}
    ]))
    .unwrap();
    let mut s = Session::new();
    assert_eq!(s.restore(&history), 1);
    assert_eq!(
        labels(&s),
        ["U: look", "I: [Image #1]", "[read(main.rs);run(python3 bench.py)]", "A: Done."]
    );
    assert_eq!(stretch(&s, 2).steps[1].targets, ["python3 bench.py"]);
    assert_eq!(
        s.image(Some("[Image #1]")).unwrap().path.to_str(),
        Some("/s/a.png")
    );
}

#[test]
fn resume_omits_old_job_batches_without_splitting_receipts() {
    let s = restore(json!([
        {"kind":"user", "text":"[Background job job_13 (build)] what does this mean?"},
        {"kind":"tool_call", "id":"fc_1", "call_id":"c1", "name":"read", "is_custom":false,
            "arguments":"{\"path\":\"a.rs\"}"},
        {"kind":"user", "text":"[Background job job_13 (cargo build) exited 0 after 9.8s. Full log: /tmp/logs/job_13.log]\n[stderr] Finished\n[Background job job_14 (test) exited 1 after 0.9s. Full log: /tmp/logs/job_14.log]\nfailed"},
        {"kind":"user", "text":"[Background job job_15 (sleep) was killed after 1.0s. Full log: /tmp/logs/job_15.log]"},
        {"kind":"user", "source":"wakeup", "text":"[message from Pip]: details"},
        {"kind":"tool_call", "id":"fc_2", "call_id":"c2", "name":"read", "is_custom":false,
            "arguments":"{\"path\":\"b.rs\"}"},
        {"kind":"assistant_message", "text":"Done."}
    ]));
    assert_eq!(labels(&s), [
        "U: [Background job job_13 (build)] what does this mean?",
        "[read(a.rs);read(b.rs)]",
        "A: Done.",
    ]);
}

#[test]
fn resume_folds_context_into_a_link_to_the_previous_thread() {
    use chicken_core::handoff::{COMPACTION_HEADER, HANDOFF_HEADER};

    for (header, label) in [
        (COMPACTION_HEADER, "context compacted"),
        (HANDOFF_HEADER, "continued from an earlier thread"),
    ] {
        let facts = format!("{header}\n\nOriginal request (11:29):\nhelp\n\nEarlier conversation, messages only: /s/conversation.md\nEvery tool call and output: /s/transcript.md");
        let s = restore(json!([
            {"kind":"user", "text":facts},
            {"kind":"user", "source":"human", "text":"keep going"}
        ]));
        assert_eq!(labels(&s), [format!("D: {label}"), "U: keep going".into()]);
        assert!(matches!(&s.items[0].block, Block::Divider { detail, .. } if detail == "/s/transcript.md"));
    }
}

#[test]
fn restored_checks_only_show_a_pass_for_a_recorded_success() {
    let s = restore(json!([
        {"kind":"tool_call", "id":"fc_1", "call_id":"c1", "name":"bash", "is_custom":false,
            "arguments":"{\"command\":\"cargo test\"}"},
        {"kind":"tool_call", "id":"fc_2", "call_id":"c2", "name":"bash", "is_custom":false,
            "arguments":"{\"command\":\"cargo check\"}"},
        {"kind":"tool_output", "call_id":"c2", "is_custom":false, "output":"exit 0 · 0.3s\nok"},
        {"kind":"tool_output", "call_id":"c1", "is_custom":false, "output":"exit 101 · 1.2s\nfailed"},
        {"kind":"assistant_message", "text":"Retrying."},
        {"kind":"tool_call", "id":"fc_3", "call_id":"c3", "name":"bash", "is_custom":false,
            "arguments":"{\"command\":\"cargo test\"}"}
    ]));
    let b0 = stretch(&s, 0).beats();
    assert_eq!((b0[0].ok, b0[0].reason.as_deref()), (Some(false), Some("exit 101")));
    assert_eq!(b0[1].ok, Some(true));
    assert_eq!(stretch(&s, 2).beats()[0].ok, None);
    assert_eq!(stretch(&s, 0).steps[0].run_ms(), Some(1200));
}

#[test]
fn compaction_shows_a_phase_or_a_flag_then_one_divider() {
    let mut s = Session::new();
    let t0 = Instant::now();
    s.begin_turn(t0);
    // Background: the model keeps working silently without showing Compacting.
    s.usage = Some(Default::default());
    s.apply_at(&ev(json!({"type": "compaction_started", "background": true})), t0);
    assert!(!s.is_compacting());
    assert!(s.items.is_empty());
    s.apply_at(
        &ev(json!({"type": "compacted", "new_session_id": "s2",
            "prev_transcript_path": "/h/sessions/s1.jsonl", "waited_ms": 0,
            "tokens_before": 247_000, "tokens_after": 18_400})),
        t0,
    );
    assert!(!s.is_compacting());
    assert!(s.usage.is_none(), "the old context meter must not survive a swap");
    assert_eq!(labels(&s), ["D: context compacted · 247k → ~18k"]);
    // Next response refines the estimate in-place to the server-reported fresh context size.
    s.apply_at(
        &AgentEvent::UsageUpdated {
            usage: chicken_core::types::TokenUsage {
                input_tokens: 21_300,
                output_tokens: 100,
                ..Default::default()
            },
            model: None,
            fast: None,
            cache_drop_warning: None,
        },
        t0,
    );
    assert_eq!(labels(&s), ["D: context compacted · 247k → 21k"]);
    // Foreground: compacting_since tracks the wait.
    let t1 = t0 + Duration::from_secs(1);
    s.apply_at(&ev(json!({"type": "compaction_started", "background": false})), t1);
    assert!(s.is_compacting());
    s.apply_at(
        &ev(json!({"type": "compacted", "new_session_id": "s3",
            "prev_transcript_path": "/h/sessions/s2.jsonl", "waited_ms": 12_000,
            "tokens_before": 251_000})),
        t1 + Duration::from_secs(12),
    );
    assert!(!s.is_compacting());
    assert_eq!(
        labels(&s),
        [
            "D: context compacted · 247k → 21k",
            "D: context compacted · 251k → fresh · waited 12s"
        ]
    );
    match &s.items[1].block {
        Block::Divider { detail, .. } => assert_eq!(detail, "/h/sessions/s2.jsonl"),
        other => panic!("{other:?}"),
    }
}

#[test]
fn turn_finished_shows_worked_duration_when_at_least_one_second() {
    let s = replay(&[
        done("All done."),
        json!({"type": "turn_finished", "elapsed_ms": 5_400_000, "summary": "x", "cancelled": false}),
    ]);
    assert_eq!(labels(&s), ["A: All done.", "D: Worked for 1h 30m"]);

    let quick = replay(&[
        done("Instant."),
        json!({"type": "turn_finished", "elapsed_ms": 500, "summary": "x", "cancelled": false}),
    ]);
    assert_eq!(labels(&quick), ["A: Instant."]);
}

#[test]
fn reasoning_only_surfaces_with_evidence_and_never_polls_on_astra() {
    let t0 = Instant::now();
    let mut s = Session::new();
    s.begin_turn(t0);
    s.apply_at(&ev(json!({"type": "reasoning_started", "item_id": "r1"})), t0);
    // Short reasoning without a summary stays invisible (Astra cadence).
    assert_eq!(s.turn.as_ref().unwrap().reasoning_headline(t0 + Duration::from_millis(800)), None);
    // Summary deltas or >=2s reasoning surface for reasoning models.
    s.apply_at(
        &ev(json!({"type": "reasoning_summary_delta", "item_id": "r1", "delta": "Inspecting source\n\nLooking at the files."})),
        t0,
    );
    let later = t0 + Duration::from_secs(2);
    assert_eq!(s.turn.as_ref().unwrap().reasoning_headline(later), Some("Looking at the files."));
    s.apply_at(
        &ev(json!({"type": "reasoning_summary_done", "item_id": "r1", "full": "Inspecting source\n\nLooking at the files."})),
        later,
    );
    s.apply_at(&ev(text("Done.")), later);
    s.apply_at(&ev(done("Done.")), later);
    s.tick(later + Duration::from_secs(2));
    assert_eq!(
        labels(&s),
        vec!["T: Inspecting source\n\nLooking at the files.", "A: Done."]
    );
}

#[test]
fn prose_knows_its_voice_and_warms_up_briefly() {
    let said = |phase: &str, t: &str| json!({"type": "text_delta", "phase": phase, "delta": t});
    let t0 = Instant::now();
    let mut s = Session::new();
    s.begin_turn(t0);
    s.apply_at(&ev(said("commentary", "Found it. ")), t0);
    assert_eq!(s.fresh().map(|f| f.chars).sum::<usize>(), 8);
    s.apply_at(&ev(call("c1", "read")), t0);
    s.apply_at(&ev(said("final_answer", "Fixed. ")), t0 + Duration::from_secs(2));
    assert_eq!(s.fresh().count(), 1, "only the newest block is fresh");
    let voices: Vec<Voice> = s
        .items
        .iter()
        .filter_map(|i| match &i.block {
            Block::Assistant(_, v) => Some(*v),
            _ => None,
        })
        .collect();
    assert_eq!(voices, [Voice::Aside, Voice::Answer]);
    assert_eq!(s.turn.as_ref().unwrap().started, t0, "one clock per turn");
}

#[test]
fn a_model_switch_leaves_a_divider() {
    let s = replay(&[
        json!({"type": "model_applied", "model": "gpt-6.3-astra", "context_window": 272000}),
        json!({"type": "model_applied", "model": "gpt-6.3-astra", "context_window": 272000}),
        json!({"type": "model_applied", "model": "gpt-6.2-sol", "context_window": 500000}),
    ]);
    // The first request's model and repeats are silent; only the change is marked.
    assert_eq!(labels(&s), vec!["D: now on GPT-6.2-Sol · 500k"]);
    assert_eq!(s.model.as_deref(), Some("gpt-6.2-sol"));
}

#[test]
fn a_job_that_wakes_the_model_gets_one_compact_row() {
    use chicken_core::broker::JobNotification;
    let mut s = Session::new();
    let job = |command: &str, exit_code, duration_ms| JobNotification {
        job_id: "j".into(),
        run_id: None,
        command: command.into(),
        exit_code,
        duration_ms,
        tail: String::new(),
        log_path: String::new(),
    };
    s.apply_wakeup(&Wakeup {
        jobs: vec![job("cargo test --all", Some(0), 8700), job("pytest -x tests/", Some(2), 300)],
        inbox: vec![],
        loops: vec![],
    });
    assert_eq!(labels(&s), ["B: cargo test --all finished · 8s", "B: pytest -x tests/ failed · exit 2"]);
}

#[test]
fn session_diffstat_keeps_closed_and_nested_agent_edits_once() {
    let mut s = replay(&[
        call("e", "edit"),
        start("a", "e", "edit", None, false),
        finish("a", "edit", true, "Edited", "updated a (+2 -1)"),
        sub("child", call("e", "code")),
        sub("child", start("a", "e", "edit", None, true)),
        sub("child", finish("a", "edit", true, "Edited", "updated b (+3 -4)")),
        sub("child", start("b", "e", "edit", None, true)),
        sub("child", finish("b", "edit", false, "Failed", "updated c (+7 -9)")),
        sub("child", sub("nested", start("a", "e", "write", None, false))),
        sub("child", sub("nested", finish("a", "write", true, "Wrote", r#"{"path":"d","lines":6}"#))),
    ]);
    assert_eq!(s.session_diffstat(), Some((11, 5)));
    assert!(s.remove_agent("nested"));
    assert_eq!(s.session_diffstat(), Some((11, 5)));
    assert!(s.remove_agent("child"));
    assert_eq!(s.session_diffstat(), Some((11, 5)));
}

#[test]
fn recent_edits_roll_across_prose_but_not_across_turns() {
    let mut session = replay(&[
        call("e1", "edit"),
        start("a1", "e1", "edit", None, false),
        finish("a1", "edit", true, "Edited", "update src/main.rs (+1 -0)\nupdate a/lib.rs (+2 -1)"),
        done("Now checking the other library."),
        call("e2", "edit"),
        start("a2", "e2", "edit", None, false),
        finish("a2", "edit", true, "Edited", "update b/lib.rs (+1 -0)"),
        call("e3", "edit"),
        start("a3", "e3", "edit", None, false),
        finish("a3", "edit", true, "Edited", "update a/lib.rs (+1 -0)"),
        call("e4", "edit"),
        start("a4", "e4", "edit", None, false),
        finish("a4", "edit", false, "Failed", "update ignored.rs"),
    ]);
    assert_eq!(
        session.turn.as_ref().unwrap().edited_summary(),
        Some("a/lib.rs, b/lib.rs and 1 more")
    );
    let fd = session.turn.as_ref().unwrap().files_display().unwrap();
    assert!(!fd.editing);
    assert_eq!((fd.added, fd.removed), (5, 1));
    session.end_turn(None);
    session.begin_turn(Instant::now());
    assert_eq!(session.turn.as_ref().unwrap().edited_summary(), None);
}

#[test]
fn user_shell_context_item_restores_as_shell_block() {
    let text = chicken_core::engine::format_user_shell_item(
        r#"echo "hi""#,
        "hi\n",
        Some(0),
        false,
    );
    let s = restore(json!([
        {"kind": "user", "source": "context", "text": text},
    ]));
    assert_eq!(labels(&s), [r#"!: echo "hi" (exit Some(0))"#]);
    match &s.items[0].block {
        Block::Shell { command, output, exit_code, running, interrupted } => {
            assert_eq!(command, r#"echo "hi""#);
            assert_eq!(output, "hi");
            assert_eq!(*exit_code, Some(0));
            assert!(!running);
            assert!(!interrupted);
        }
        other => panic!("expected Block::Shell, got {other:?}"),
    }
}

#[test]
fn streaming_edit_updates_preview_target_across_files() {
    let s = replay(&[
        call("e1", "edit"),
        json!({"type": "tool_input_delta", "call_id": "e1", "delta": "*** Begin Patch\n*** Update File: src/app.rs\n@@\n-old1\n-old2\n+new1\n"}),
        json!({"type": "tool_input_delta", "call_id": "e1", "delta": "+new2\n+new3\n*** Update File: src/ui.rs\n+hi\n"}),
        json!({"type": "tool_input_delta", "call_id": "e1", "delta": " unchanged context\n"}),
    ]);
    let step = &stretch(&s, 0).steps[0];
    assert_eq!(step.preview_target.as_deref(), Some("ui.rs +1"));
}

#[test]
fn standalone_image_closes_open_stretch_so_subsequent_work_goes_below() {
    let s = replay(&[
        call("c1", "read"),
        start("a1", "c1", "read", Some("src/main.rs"), false),
        finish("a1", "read", true, "Read src/main.rs", "ok"),
        json!({
            "type": "image_displayed",
            "image": {"path": "/tmp/chart.png", "mime_type": "image/png", "data_base64": "AA=="},
            "caption": "chart.png"
        }),
        call("c2", "read"),
        start("a2", "c2", "read", Some("src/lib.rs"), false),
        finish("a2", "read", true, "Read src/lib.rs", "ok"),
    ]);
    assert_eq!(
        labels(&s),
        ["[read(main.rs)]", "I: chart.png", "[read(lib.rs)]"]
    );
}

#[test]
fn restores_persisted_question_blocks_on_resume() {
    let s = restore(json!([
        {"kind":"user", "source":"human", "text":"ask me"},
        {"kind":"tool_call", "id":"fc_1", "call_id":"c1", "name":"ask", "is_custom":false, "arguments":"{}"},
        {"kind":"tool_output", "call_id":"c1", "is_custom":false,
            "output":"Question sent to the user (q_1). Their answer will arrive when they respond."},
        {"kind":"user", "source":"wakeup", "text":"[question q_1 answered]\nStorage: SQLite",
            "questions":[{"answers":[{"header":"Storage", "question":"Where should sessions live?",
                "selected":["SQLite"]}]}]},
        {"kind":"user", "source":"wakeup", "text":"[question q_2] The user did not answer.",
            "questions":[{"answers":[{"question":"Deploy now?", "selected":[]}],
                "cancelled":true, "timed_out":true}]}
    ]));
    assert_eq!(labels(&s), ["U: ask me", "Q: Storage=SQLite", "Q: unanswered"]);
}

#[test]
fn yolo_fence_transitions_render_as_dividers_live_and_on_restore() {
    use chicken_core::engine::{YOLO_DISABLED_NOTICE, YOLO_ENABLED_NOTICE};

    let mut live = Session::new();
    live.apply(&AgentEvent::FenceChanged { yolo: true, agents_own: false });
    live.apply(&AgentEvent::FenceChanged { yolo: false, agents_own: false });
    assert_eq!(
        labels(&live),
        [
            "D: yolo on · credential fence off",
            "D: yolo off · credential fence on",
        ]
    );

    let restored = restore(json!([
        {"kind":"user", "source":"context", "text":YOLO_ENABLED_NOTICE},
        {"kind":"user", "source":"human", "text":"retry"},
        {"kind":"user", "source":"context", "text":YOLO_DISABLED_NOTICE}
    ]));
    assert_eq!(
        labels(&restored),
        [
            "D: yolo on · credential fence off",
            "U: retry",
            "D: yolo off · credential fence on",
        ]
    );
}

#[test]
fn speed_weights_timed_responses_and_ignores_untimed_ones() {
    let usage = |out: u64, first: u64, gen_ms: u64| {
        json!({"type": "usage_updated", "cache_drop_warning": null, "usage": {
            "input_tokens": 1000, "cached_input_tokens": 900, "output_tokens": out,
            "reasoning_output_tokens": 0, "total_tokens": 1000 + out,
            "first_output_ms": first, "generation_ms": gen_ms}})
    };
    let s = replay(&[
        usage(400, 800, 10_000),
        // Older events have no timing: counted as usage, not speed.
        json!({"type": "usage_updated", "cache_drop_warning": null, "usage": {
            "input_tokens": 1000, "cached_input_tokens": 900, "output_tokens": 50,
            "reasoning_output_tokens": 0, "total_tokens": 1050}}),
        usage(200, 1200, 2_000),
        // Too short to quote on its own, but still part of the average.
        usage(5, 3000, 500),
    ]);
    assert_eq!(s.usage_calls, 4);
    assert_eq!(s.speed.last_rate, Some(100.0));
    let avg = s.speed.average_rate().unwrap();
    assert!((avg - 605.0 / 12.5).abs() < 1e-9, "{avg}");
    assert_eq!(s.speed.median_first_output_ms(), Some(1200));
}

#[test]
fn cumulative_usage_prices_each_request_and_includes_compactions_and_subagents() {
    use chicken_core::types::{AgentEvent, TokenUsage};
    let t0 = Instant::now();
    let mut root = Session::new();

    // 1. Main call on gpt-6.3-astra (normal): 1M fresh input -> $16.00.
    root.apply_at(
        &AgentEvent::UsageUpdated {
            usage: chicken_core::types::TokenUsage {
                input_tokens: 1_000_000,
                output_tokens: 0,
                first_output_ms: 500,
                generation_ms: 1_000,
                ..Default::default()
            },
            model: Some("gpt-6.3-astra".into()),
            fast: Some(false),
            cache_drop_warning: None,
        },
        t0,
    );

    // 2. Main compaction on gpt-6.3-astra (fast 2x): 1M cached input -> $0.80 * 2 = $1.60.
    // Must not overwrite context meter (`root.usage`) or `root.speed`.
    root.apply_at(
        &AgentEvent::CompactionUsage {
            usage: TokenUsage {
                input_tokens: 1_000_000,
                cached_input_tokens: 1_000_000,
                output_tokens: 0,
                first_output_ms: 9_999,
                generation_ms: 10_000,
                ..Default::default()
            },
            model: "gpt-6.3-astra".into(),
            fast: true,
        },
        t0,
    );
    assert_eq!(root.usage.as_ref().unwrap().input_tokens, 1_000_000);
    assert_eq!(root.speed.median_first_output_ms(), Some(500));

    // 3. Main switches to gpt-5.4-mini (normal) after compaction: 1M fresh input -> $0.75.
    root.apply_at(
        &AgentEvent::Compacted {
            new_session_id: "s2".into(),
            prev_transcript_path: "/tmp/s1".into(),
            waited_ms: 0,
            tokens_before: 200_000,
            tokens_after: 10_000,
        },
        t0,
    );
    root.apply_at(
        &AgentEvent::UsageUpdated {
            usage: chicken_core::types::TokenUsage {
                input_tokens: 1_000_000,
                ..Default::default()
            },
            model: Some("gpt-5.4-mini".into()),
            fast: Some(false),
            cache_drop_warning: None,
        },
        t0,
    );

    // 4. Subagent runs a turn on gpt-5.4-mini (fast 2x: $1.50) and compacts on gpt-6.3-astra ($0.80),
    // then closes — all its usage & cost must fold into root.
    root.apply_at(
        &AgentEvent::SubagentSpawned {
            activity_id: "a1".into(),
            session_id: "c1".into(),
            prompt: "work".into(),
            name: "agent-1".into(),
        },
        t0,
    );
    root.apply_at(
        &AgentEvent::Subagent {
            activity_id: "a1".into(),
            event: Box::new(AgentEvent::UsageUpdated {
                usage: TokenUsage {
                    input_tokens: 1_000_000,
                    ..Default::default()
                },
                model: Some("gpt-5.4-mini".into()),
                fast: Some(true),
                cache_drop_warning: None,
            }),
        },
        t0,
    );
    root.apply_at(
        &AgentEvent::Subagent {
            activity_id: "a1".into(),
            event: Box::new(AgentEvent::CompactionUsage {
                usage: TokenUsage {
                    input_tokens: 1_000_000,
                    cached_input_tokens: 1_000_000,
                    ..Default::default()
                },
                model: "gpt-6.3-astra".into(),
                fast: false,
            }),
        },
        t0,
    );
    root.apply_at(
        &AgentEvent::SubagentClosed {
            activity_id: "a1".into(),
        },
        t0,
    );

    let summary = root.session_usage();
    assert_eq!(summary.calls, 5);
    assert_eq!(summary.usage.input_tokens, 5_000_000);
    assert_eq!(summary.usage.cached_input_tokens, 2_000_000);
    // $16.00 + $1.60 + $0.75 + $1.50 + $0.80 = $20.65
    assert!((summary.cost_usd - 20.65).abs() < 1e-6, "got {}", summary.cost_usd);
}

#[test]
fn subagent_message_during_streaming_prose_does_not_duplicate_or_split_text() {
    use chicken_core::types::AgentEvent;
    let t0 = Instant::now();
    let mut root = Session::new();
    root.apply_at(&AgentEvent::TurnStarted { turn_id: 1 }, t0);
    root.apply_at(
        &AgentEvent::SubagentSpawned {
            activity_id: "a1".into(),
            session_id: "c1".into(),
            prompt: "task".into(),
            name: "agent-7".into(),
        },
        t0,
    );

    // Main streams prose across two chunks; a subagent message + TurnFinished arrive mid-stream
    // before main's TextDone.
    root.apply_at(
        &AgentEvent::TextDelta {
            phase: Some("commentary".into()),
            delta: "The four changes are in. ".into(),
        },
        t0,
    );
    root.apply_at(
        &AgentEvent::Subagent {
            activity_id: "a1".into(),
            event: Box::new(AgentEvent::MessageSent {
                to: "parent".into(),
                text: "Task 2 complete.".into(),
            }),
        },
        t0,
    );
    root.apply_at(
        &AgentEvent::TextDelta {
            phase: Some("commentary".into()),
            delta: "All tests pass.".into(),
        },
        t0,
    );
    root.apply_at(
        &AgentEvent::Subagent {
            activity_id: "a1".into(),
            event: Box::new(AgentEvent::TurnFinished {
                elapsed_ms: 1500,
                summary: String::new(),
                cancelled: false,
            }),
        },
        t0,
    );
    root.apply_at(
        &AgentEvent::TextDone {
            phase: Some("commentary".into()),
            full: "The four changes are in. All tests pass.".into(),
        },
        t0,
    );

    let assistant_blocks: Vec<&str> = root
        .items
        .iter()
        .filter_map(|it| match &it.block {
            Block::Assistant(text, _) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        assistant_blocks,
        vec!["The four changes are in. All tests pass."],
        "streamed prose must neither split nor duplicate on TextDone: {:?}",
        labels(&root)
    );
    // Deferred subagent message and finish status must flush right after the prose finishes.
    assert!(
        root.items.iter().any(|it| matches!(&it.block, Block::Message { peer, outgoing: false, text } if peer == "agent-7" && text == "Task 2 complete.")),
        "missing deferred subagent message: {:?}",
        labels(&root)
    );
    assert!(
        root.items.iter().any(|it| matches!(&it.block, Block::Status { text, failed: false, .. } if text == "agent-7 finished")),
        "missing deferred subagent finish status: {:?}",
        labels(&root)
    );
}
