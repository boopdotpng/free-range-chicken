//! End-to-end engine tests against the scripted model: real tools, real QuickJS, real shell.

use chicken_core::engine::{Engine, EngineHandle, EngineOptions};
use chicken_core::profile::ToolMode;
use chicken_core::testing::{ScriptedModel, Step, call, code, edit, text};
use chicken_core::types::{AgentEvent, HistoryItem};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

fn options_resume(dir: &Path, model: &ScriptedModel, like: &EngineOptions) -> EngineOptions {
    let mut opts = options(dir, model);
    opts.resume_session = like.resume_session.clone();
    opts
}

fn options(dir: &Path, model: &ScriptedModel) -> EngineOptions {
    let mut opts = EngineOptions::new(dir.to_path_buf(), Arc::new(model.clone()));
    opts.home = dir.with_file_name("state");
    opts.connect_mcp = false;
    opts
}

async fn engine(
    dir: &Path,
    model: &ScriptedModel,
    mode: ToolMode,
) -> (Engine, EngineHandle, mpsc::UnboundedReceiver<AgentEvent>) {
    let mut opts = options(dir, model);
    opts.tool_mode = mode;
    Engine::new(opts).await.unwrap()
}

fn tool_outputs(history: &[HistoryItem]) -> Vec<String> {
    history
        .iter()
        .filter_map(|h| match h {
            HistoryItem::ToolOutput { output, .. } => Some(output.clone()),
            _ => None,
        })
        .collect()
}

fn user_texts(history: &[HistoryItem]) -> Vec<String> {
    history
        .iter()
        .filter_map(|h| match h {
            HistoryItem::User { text, .. } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().canonicalize().unwrap().join("workspace");
    std::fs::create_dir(&p).unwrap();
    (d, p)
}

/// Every tool call in history must have exactly one output (the API rejects anything else).
fn assert_paired(history: &[HistoryItem]) {
    let calls: Vec<&String> = history
        .iter()
        .filter_map(|h| match h {
            HistoryItem::ToolCall { call_id, .. } => Some(call_id),
            _ => None,
        })
        .collect();
    for c in &calls {
        let n = history
            .iter()
            .filter(|h| matches!(h, HistoryItem::ToolOutput { call_id, .. } if call_id == *c))
            .count();
        assert_eq!(n, 1, "tool call {c} has {n} outputs");
    }
}

#[tokio::test]
async fn direct_tools_read_edit_bash() {
    let (_d, dir) = tmp();
    std::fs::write(dir.join("hello.txt"), "one\ntwo\nthree\n").unwrap();
    let model = ScriptedModel::new(vec![
        vec![
            text("Let me look."),
            call("read", json!({"path": "hello.txt"})),
            edit(
                "*** Begin Patch\n*** Update File: hello.txt\n one\n-two\n+TWO\n three\n*** End Patch\n",
            ),
            call(
                "bash",
                json!({"command": "cat hello.txt && echo err >&2 && exit 3"}),
            ),
        ],
        vec![text("Done.")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    let report = eng.run_turn("change two", vec![]).await.unwrap();

    assert_eq!(report.final_text, "Done.");
    assert_eq!(
        std::fs::read_to_string(dir.join("hello.txt")).unwrap(),
        "one\nTWO\nthree\n"
    );
    let outs = tool_outputs(eng.history());
    assert_eq!(outs.len(), 3);
    assert!(outs[0].contains("    2| two"), "read output: {}", outs[0]);
    assert!(
        outs[1].contains("hello.txt (+1 -1)"),
        "edit output: {}",
        outs[1]
    );
    assert!(outs[2].starts_with("exit 3"), "bash output: {}", outs[2]);
    assert!(outs[2].contains("TWO") && outs[2].contains("err"));
    // Second request carries all three outputs.
    let reqs = model.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(tool_outputs(&reqs[1]).len(), 3);
    assert!(
        report.summary.contains("1 read") && report.summary.contains("1 edit (+1/-1)"),
        "{}",
        report.summary
    );
    assert_paired(eng.history());
}

#[tokio::test]
async fn failed_patch_changes_nothing() {
    let (_d, dir) = tmp();
    std::fs::write(dir.join("a.txt"), "a\n").unwrap();
    std::fs::write(dir.join("b.txt"), "b\n").unwrap();
    let model = ScriptedModel::new(vec![
        vec![edit(
            "*** Begin Patch\n*** Update File: a.txt\n-a\n+A\n*** Update File: b.txt\n-nope\n+B\n*** End Patch\n",
        )],
        vec![text("ok")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    eng.run_turn("go", vec![]).await.unwrap();
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "a\n");
    let outs = tool_outputs(eng.history());
    assert!(
        outs[0].starts_with("Error:") && outs[0].contains("No files changed"),
        "{}",
        outs[0]
    );
}

#[tokio::test]
async fn code_mode_state_persists_and_redeclares() {
    let (_d, dir) = tmp();
    std::fs::write(dir.join("n.json"), r#"{"n": 40}"#).unwrap();
    let model = ScriptedModel::new(vec![
        vec![code(
            "const cfg = JSON.parse(await read('n.json'));\nfunction add(x) { return cfg.n + x }\nclass Box {}\nadd(1)",
        )],
        vec![code(
            "const cfg = { n: 100 };\nclass Box {}\nlog('logged', [1,2]);\nadd(2)",
        )],
        vec![code(
            "const { a, b: [c] } = { a: 1, b: [2] };\nlet r = await Promise.all([bash('echo hi'), sleep(5)]);\n({ a, c, out: r[0].stdout.trim(), exit: r[0].exit })",
        )],
        vec![code("throw new Error('boom')")],
        vec![text("done")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Code).await;
    eng.run_turn("go", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    assert_eq!(outs[0], "41");
    assert!(
        outs[1].contains("logged") && outs[1].ends_with("102"),
        "{}",
        outs[1]
    );
    assert!(
        outs[2].contains("\"out\": \"hi\"")
            && outs[2].contains("\"exit\": 0")
            && outs[2].contains("\"c\": 2"),
        "{}",
        outs[2]
    );
    assert!(outs[3].contains("Error: Error: boom"), "{}", outs[3]);
}

#[tokio::test]
async fn code_bash_throws_on_failure_unless_nothrow() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![code(
            "let r = await bash('exit 4', {nothrow: true}); r.exit",
        )],
        vec![code(
            "try { await bash('echo bad >&2; exit 2') } catch (e) { e.result.exit + ':' + e.message }",
        )],
        vec![text("done")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Code).await;
    eng.run_turn("go", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    assert_eq!(outs[0], "4");
    assert!(
        outs[1].starts_with("2:bash exited 2") && outs[1].contains("bad"),
        "{}",
        outs[1]
    );
}

#[tokio::test]
async fn cancel_kills_running_bash_and_keeps_history_consistent() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![
            call(
                "bash",
                json!({"command": "sleep 30; echo never", "timeout_ms": 60000}),
            ),
            call("bash", json!({"command": "touch should_not_exist"})),
        ],
        vec![text("after")],
    ]);
    let (mut eng, h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    let h2 = h.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(400)).await;
        h2.cancel();
    });
    let t = Instant::now();
    let report = eng.run_turn("go", vec![]).await.unwrap();
    assert!(
        t.elapsed() < Duration::from_secs(8),
        "cancel took {:?}",
        t.elapsed()
    );
    assert!(report.cancelled);
    assert!(
        !dir.join("should_not_exist").exists(),
        "queued call ran after cancel"
    );
    let outs = tool_outputs(eng.history());
    assert_eq!(outs.len(), 2);
    assert!(outs[0].contains("interrupted"), "{}", outs[0]);
    assert!(outs[1].contains("not run"), "{}", outs[1]);
    assert!(
        user_texts(eng.history())
            .last()
            .unwrap()
            .contains("interrupted")
    );
    assert_paired(eng.history());

    // The engine is usable again afterwards.
    let report = eng.run_turn("again", vec![]).await.unwrap();
    assert_eq!(report.final_text, "after");
}

#[tokio::test]
async fn cancel_interrupts_code_loop_and_stuck_promise() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![]);
    let (mut eng, h, mut events) = engine(&dir, &model, ToolMode::Code).await;

    for (script, check, expected, interruption) in [
        (
            "globalThis.kept = 7; await write('marker', 'x'); while (true) {}",
            "kept",
            "7",
            "Interrupted by the user",
        ),
        (
            "await write('marker', 'x'); await new Promise(() => {})",
            "typeof kept",
            "undefined",
            "reset",
        ),
    ] {
        model.push_response(vec![code(script)]);
        let cancel_when_running = async {
            // The marker comes from inside QuickJS, not from the model announcing the call.
            while let Some(event) = events.recv().await {
                if matches!(event, AgentEvent::ToolActivityFinished { from_code_mode: true, .. }) {
                    h.cancel();
                    return;
                }
            }
        };
        let (report, ()) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(eng.run_turn("interrupt", vec![]), cancel_when_running)
        })
        .await
        .unwrap_or_else(|_| panic!("failed to interrupt {script}"));
        assert!(report.unwrap().cancelled);
        let outs = tool_outputs(eng.history());
        assert!(outs.last().unwrap().contains(interruption), "{outs:?}");

        // A successful tool call always needs a terminal response in the same turn.
        model.push_response(vec![code(check)]);
        model.push_response(vec![text("checked")]);
        let report = tokio::time::timeout(Duration::from_secs(5), eng.run_turn("check", vec![]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(report.final_text, "checked");
        assert_eq!(tool_outputs(eng.history()).last().unwrap(), expected);
        assert_paired(eng.history());
    }
}

#[tokio::test]
async fn steers_bundle_after_commentary_and_all_tools_without_interrupting() {
    let (_d, dir) = tmp();
    let start = Arc::new(tokio::sync::Notify::new());
    let finish = Arc::new(tokio::sync::Notify::new());
    let model = ScriptedModel::new(vec![
        vec![
            Step::Reasoning("Planning".into()),
            Step::Wait(start.clone()),
            text("I'll check."),
            call("bash", json!({"command":"echo first"})),
            Step::Wait(finish.clone()),
            call("bash", json!({"command":"echo second"})),
        ],
        vec![text("I will check that too."), code("6 * 7")],
        vec![text("done")],
    ]);
    let (mut eng, h, mut events) = engine(&dir, &model, ToolMode::Hybrid).await;
    let steer = async {
        while let Some(event) = events.recv().await {
            match event {
                AgentEvent::ReasoningSummaryDelta { .. } => {
                    assert!(h.steer("also check the tests"));
                    assert!(!h.steer("  "));
                    start.notify_one();
                }
                AgentEvent::ToolActivityStarted { .. } => {
                    assert!(h.steer("and show the result"));
                    assert_eq!(h.queued_steers().len(), 2);
                    assert_eq!(model.requests().len(), 1);
                    finish.notify_one();
                    break;
                }
                _ => {}
            }
        }
    };
    let (report, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(eng.run_turn("go", vec![]), steer)
    })
    .await
    .unwrap();
    assert_eq!(report.unwrap().final_text, "done");
    let requests = model.requests();
    assert_eq!(requests.len(), 3);
    let bundle = "also check the tests\n\nand show the result";
    for request in &requests[1..] {
        assert_eq!(user_texts(request), ["go", bundle]);
    }
    assert!(matches!(requests[1].last(), Some(HistoryItem::User { text, .. }) if text == bundle));
    let outs = tool_outputs(&requests[1]);
    assert_eq!(outs.len(), 2);
    assert!(outs[0].contains("first") && outs[1].contains("second"));
    assert_eq!(tool_outputs(&requests[2])[2], "42");
    assert!(requests[1].iter().any(|item| matches!(item, HistoryItem::AssistantMessage { phase: Some(p), text, .. } if p == "commentary" && text == "I'll check.")));
    let mut injected = Vec::new();
    while let Ok(event) = events.try_recv() {
        if let AgentEvent::SteerInjected { text } = event {
            injected.push(text);
        }
    }
    assert_eq!(injected, [bundle]);
    assert_paired(eng.history());
}

#[tokio::test]
async fn media_steers_reach_the_next_request_with_their_text() {
    use chicken_core::types::{AudioAttachment, ImageAttachment};
    let (_d, dir) = tmp();
    let gate = Arc::new(tokio::sync::Notify::new());
    let model = ScriptedModel::new(vec![
        vec![call("bash", json!({"command":"echo ready"})), Step::Wait(gate.clone())],
        vec![text("received")],
    ]);
    let (mut eng, h, mut events) = engine(&dir, &model, ToolMode::Hybrid).await;
    let image = ImageAttachment {
        path: "shot.png".into(),
        mime_type: "image/png".into(),
        data_base64: "YWJj".into(),
        label: Some("Image #1".into()),
    };
    let audio = AudioAttachment {
        format: "wav".into(),
        data_base64: "UklGRg==".into(),
        ..Default::default()
    };
    let steer = async {
        while let Some(ev) = events.recv().await {
            if matches!(ev, AgentEvent::ToolActivityStarted { .. }) {
                assert!(h.steer_media("draft", vec![image.clone()], vec![]));
                assert_eq!(h.take_queued_steers(), ["draft"]);
                assert!(h.steer("look here"));
                assert!(h.steer_media("[Image #1]", vec![image], vec![]));
                assert!(h.steer_media("[Audio #1]", vec![], vec![audio]));
                gate.notify_one();
                break;
            }
        }
    };
    let (report, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(eng.run_turn("go", vec![]), steer)
    }).await.unwrap();
    assert_eq!(report.unwrap().final_text, "received");
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(user_texts(&requests[1]), ["go", "look here\n\n[Image #1]\n\n[Audio #1]"]);
    let last = requests[1].last().unwrap().to_wire_value();
    assert_eq!(last["content"], json!([
        {"type":"input_text", "text":"look here\n\n[Image #1]\n\n[Audio #1]"},
        {"type":"input_image", "image_url":"data:image/png;base64,YWJj", "detail":"auto"},
        {"type":"input_audio", "audio_url":"data:audio/wav;base64,UklGRg=="}
    ]));
    assert!(h.queued_steers().is_empty());
    assert_paired(eng.history());
}

#[tokio::test]
async fn late_steer_continues_final_answer_once_and_can_be_revised() {
    let (_d, dir) = tmp();
    let finish = Arc::new(tokio::sync::Notify::new());
    let model = ScriptedModel::new(vec![
        vec![text("first answer"), Step::Wait(finish.clone())],
        vec![text("handled late steer")],
    ]);
    let (mut eng, h, mut events) = engine(&dir, &model, ToolMode::Hybrid).await;
    let steer = async {
        while let Some(ev) = events.recv().await {
            if matches!(ev, AgentEvent::TextDelta { phase: Some(p), .. } if p == "final_answer") {
                assert!(h.steer("draft"));
                assert_eq!(h.take_queued_steers(), ["draft"]);
                assert!(h.steer("revised"));
                assert!(h.steer("second"));
                finish.notify_one();
                break;
            }
        }
    };
    let (report, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(eng.run_turn("go", vec![]), steer)
    })
    .await
    .unwrap();
    assert_eq!(report.unwrap().final_text, "handled late steer");
    let requests = model.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(user_texts(&requests[1]), ["go", "revised\n\nsecond"]);
    assert!(
        matches!(&requests[1][requests[1].len()-2], HistoryItem::AssistantMessage { text, .. } if text == "first answer")
    );
    assert!(!h.steer("too late"));
    assert!(h.queued_steers().is_empty());
}

#[tokio::test]
async fn read_only_calls_run_in_parallel() {
    let (_d, dir) = tmp();
    for i in 0..6 {
        std::fs::write(dir.join(format!("f{i}.txt")), format!("file {i}\n")).unwrap();
    }
    let mut calls: Vec<Step> = (0..6)
        .map(|i| call("read", json!({"path": format!("f{i}.txt")})))
        .collect();
    calls.push(call("bash", json!({"command": "echo after-reads"})));
    let model = ScriptedModel::new(vec![calls, vec![text("ok")]]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    eng.run_turn("go", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    assert_eq!(outs.len(), 7);
    for i in 0..6 {
        assert!(
            outs[i].contains(&format!("file {i}")),
            "outputs out of order: {outs:?}"
        );
    }
    assert!(outs[6].contains("after-reads"));
}

#[tokio::test]
async fn reads_observe_mutations_in_model_order() {
    let (_d, dir) = tmp();
    std::fs::write(dir.join("x"), "before\n").unwrap();
    let model = ScriptedModel::new(vec![
        vec![
            call("read", json!({"path": "x"})),
            call("bash", json!({"command": "echo after > x"})),
            call("read", json!({"path": "x"})),
        ],
        vec![text("done")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    eng.run_turn("change", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    assert!(outs[0].contains("before"), "{outs:?}");
    assert!(outs[2].contains("after"), "{outs:?}");
}

#[tokio::test]
async fn background_job_result_reaches_model() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![call(
            "bash",
            json!({"command": "sleep 0.8; echo job-finished", "timeout_ms": 500}),
        )],
        vec![call("bash", json!({"command": "sleep 1"}))],
        vec![text("saw it")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    eng.run_turn("go", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    assert!(outs[0].contains("background as job_"), "{}", outs[0]);
    let reqs = model.requests();
    assert!(reqs[2].iter().any(|item| matches!(item, HistoryItem::User {
        source: chicken_core::types::UserSource::Wakeup, ..
    })));
    let note = user_texts(&reqs[2])
        .into_iter()
        .find(|t| t.contains("Background job"))
        .expect("no job note");
    assert!(
        note.contains("exited 0") && note.contains("job-finished"),
        "{note}"
    );
}

#[tokio::test]
async fn subagents_run_in_parallel_and_report_back() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![code(
            "const rs = await Promise.all([agent('task A', {fork: false}), agent('task B')]); rs.sort().join(' | ')",
        )],
        vec![text("report one")],
        vec![text("report two")],
        vec![text("done")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Code).await;
    eng.run_turn("go", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    assert_eq!(outs[0], "report one | report two");
    // The forked subagent saw the parent's conversation; the fresh one did not.
    let reqs = model.requests();
    let sub_reqs: Vec<_> = reqs[1..3].to_vec();
    let forked = sub_reqs
        .iter()
        .find(|r| user_texts(r).iter().any(|t| t.contains("task B")))
        .unwrap();
    let fresh = sub_reqs
        .iter()
        .find(|r| user_texts(r).iter().any(|t| t.contains("task A")))
        .unwrap();
    assert!(user_texts(forked).iter().any(|t| t == "go"));
    assert!(!user_texts(fresh).iter().any(|t| t == "go"));
}

#[tokio::test]
async fn user_compact_keeps_js_state_and_rolling_user_words_across_compactions() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![code("globalThis.persisted = 42; 'set'")],
        vec![text("first reply")],
        vec![text("second reply")],
        vec![code("globalThis.persisted")],
        vec![text("still alive")],
    ]);
    let (mut eng, _h, mut ev) = engine(&dir, &model, ToolMode::Code).await;
    let first_session = eng.session_id().await;

    // Message 1 is casual; Message 2 is the real task.
    eng.run_turn("How does this harness make you feel?", vec![])
        .await
        .unwrap();
    eng.run_turn("Compare both harnesses. Keep my tree untouched.", vec![])
        .await
        .unwrap();

    // Compaction #1 (user-initiated `/compact`): keeps JS state and carries both messages.
    eng.compact().await.unwrap();
    assert_ne!(eng.session_id().await, first_session);
    let after_first = user_texts(eng.history()).remove(0);
    assert!(after_first.contains("How does this harness make you feel?"), "{after_first}");
    assert!(
        after_first.contains("Compare both harnesses. Keep my tree untouched."),
        "{after_first}"
    );
    let mut saw_compacted = false;
    while let Ok(e) = ev.try_recv() {
        saw_compacted |= matches!(e, AgentEvent::Compacted { .. });
    }
    assert!(saw_compacted);

    // Compaction #2 (with no new user message in between): message 2 MUST STILL survive verbatim!
    eng.compact().await.unwrap();
    let after_second = user_texts(eng.history()).remove(0);
    assert!(after_second.contains("How does this harness make you feel?"), "{after_second}");
    assert!(
        after_second.contains("Compare both harnesses. Keep my tree untouched."),
        "second compaction must preserve rolling user utterances: {after_second}"
    );

    // Persistent QuickJS state survives across compactions.
    let r = eng.run_turn("check js", vec![]).await.unwrap();
    assert_eq!(r.final_text, "still alive");
    assert_eq!(tool_outputs(eng.history())[0], "42");
}

#[tokio::test]
async fn subagents_receive_identity_facts_fresh_and_forked() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![code(
            "await Promise.all([agent('fresh task', {fork: false}), agent('forked task')])",
        )],
        vec![text("fresh ok")],
        vec![text("forked ok")],
        vec![text("all done")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Code).await;
    eng.run_turn("parent context", vec![]).await.unwrap();
    let reqs = model.requests();
    let sub_reqs = &reqs[1..3];
    let fresh = sub_reqs
        .iter()
        .find(|r| user_texts(r).iter().any(|t| t.contains("fresh task")))
        .unwrap();
    let forked = sub_reqs
        .iter()
        .find(|r| user_texts(r).iter().any(|t| t.contains("forked task")))
        .unwrap();

    let fresh_msgs = user_texts(fresh);
    assert!(fresh_msgs[0].contains("<agent>"), "{fresh_msgs:?}");
    assert!(fresh_msgs[0].contains("parent: main"), "{fresh_msgs:?}");
    assert!(fresh_msgs[0].contains("final_response_recipient: parent"), "{fresh_msgs:?}");
    assert!(fresh_msgs[0].contains("javascript_context: independent"), "{fresh_msgs:?}");
    assert_eq!(fresh_msgs.last().unwrap(), "fresh task");

    let forked_msgs = user_texts(forked);
    assert_eq!(forked_msgs[0], "parent context", "forked prefix preserved verbatim");
    assert!(forked_msgs[1].contains("<agent>"), "{forked_msgs:?}");
    assert!(forked_msgs[1].contains("parent: main"), "{forked_msgs:?}");
    assert_eq!(forked_msgs.last().unwrap(), "forked task");
}

#[tokio::test]
async fn bash_stdin_opt_in_enables_jobs_input() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![code(r#"
            // Default bash uses /dev/null stdin and returns a clear error on jobs("input", ...).
            const j1 = await bash("sleep 2", { timeout_ms: 50 });
            let err = "";
            try { await jobs("input", j1.job_id, "hi\n"); } catch (e) { err = e.message; }
            await jobs("kill", j1.job_id);

            // Opt-in { stdin: true } accepts input and exits cleanly.
            const j2 = await bash("IFS= read -r line; echo GOT:$line", { timeout_ms: 50, stdin: true });
            await jobs("input", j2.job_id, "from-stdin\n");
            const w = await wait({ job: j2.job_id, timeout_ms: 5000 });
            const st = await jobs("status", j2.job_id);
            JSON.stringify({ err, w, tail: st.tail.trim() })
        "#)],
        vec![text("done")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Code).await;
    eng.run_turn("test stdin", vec![]).await.unwrap();
    let out: serde_json::Value = serde_json::from_str(&tool_outputs(eng.history())[0]).unwrap();
    assert!(
        out["err"].as_str().unwrap_or("").contains("stdin: true"),
        "unexpected error: {out}"
    );
    assert_eq!(out["w"]["event"], "job_completed", "{out}");
    assert_eq!(out["w"]["exit"], 0, "{out}");
    assert!(
        out["tail"].as_str().unwrap_or("").contains("GOT:from-stdin"),
        "{out}"
    );
}

#[tokio::test]
async fn wait_suspends_for_job_agent_and_returns_idle_when_empty() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![code(r#"
            const idle = await wait();
            const bg = await agent("say hi", { background: true, fork: false });
            const woke = await wait({ agent: bg, timeout_ms: 5000 });
            JSON.stringify({ idle, woke, bg })
        "#)],
        vec![text("hi from child")],
        vec![text("all waited")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Code).await;
    eng.run_turn("test wait", vec![]).await.unwrap();
    let out: serde_json::Value = serde_json::from_str(&tool_outputs(eng.history())[0]).unwrap();
    assert_eq!(out["idle"]["event"], "idle", "{out}");
    assert_eq!(out["woke"]["event"], "agent_finished", "{out}");
    assert_eq!(out["woke"]["agent"], out["bg"], "{out}");
}

#[tokio::test]
async fn no_context_hint_is_appended_to_tool_outputs() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![call("bash", json!({"command": "echo pure_output"}))],
        vec![text("done")],
    ]);
    let mut opts = options(&dir, &model);
    opts.compact = None;
    opts.model_info.context_window = 100; // tiny window so usage immediately exceeds 75%
    let (mut eng, _h, _ev) = Engine::new(opts).await.unwrap();
    eng.allow_past_ceiling();
    eng.run_turn("run something", vec![]).await.unwrap();
    let out = &tool_outputs(eng.history())[0];
    assert!(out.contains("pure_output"), "{out}");
    assert!(
        !out.contains("[context:"),
        "tool outputs must not inject context hints: {out}"
    );
}

#[tokio::test]
async fn huge_paste_pauses_at_the_ceiling_before_sending() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![vec![text("read it")]]);
    let mut opts = options(&dir, &model);
    opts.compact = None; // manual mode: pause and let the user choose
    let (mut eng, _h, mut ev) = Engine::new(opts).await.unwrap();
    let paste = "z".repeat(1_200_000);
    let r = eng.run_turn(&paste, vec![]).await.unwrap();
    assert!(r.context_full && !r.cancelled);
    assert!(model.requests().is_empty(), "nothing may be sent past the ceiling");
    let mut saw = false;
    while let Ok(e) = ev.try_recv() {
        saw |= matches!(e, AgentEvent::ContextFull { estimated_tokens, .. } if estimated_tokens > 272_000);
    }
    assert!(saw);
    // The user chooses to pay for it.
    eng.allow_past_ceiling();
    let r = eng.run_turn("go on", vec![]).await.unwrap();
    assert_eq!(r.final_text, "read it");
}

#[tokio::test]
async fn compact_clips_huge_original_request_and_saves_in_full() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![vec![text("fresh and ready")]]);
    let mut opts = options(&dir, &model);
    opts.compact = None; // manual mode: pause and let the user choose
    let (mut eng, _h, _ev) = Engine::new(opts).await.unwrap();
    let paste = format!("keep the API stable. {}", "z".repeat(1_200_000));
    assert!(eng.run_turn(&paste, vec![]).await.unwrap().context_full);
    let old_conversation = eng.session_dir().await.join("conversation.md");

    eng.compact().await.unwrap();
    let first = user_texts(eng.history()).remove(0);
    assert!(first.contains("Original request ("), "{first}");
    assert!(first.contains("keep the API stable."), "the user's words survive verbatim");
    assert!(first.contains("more characters: "), "the paste is clipped");
    assert!(first.len() < 10_000, "{}", first.len());
    assert!(first.contains(&old_conversation.display().to_string()));
    let saved = std::fs::read_to_string(eng.session_dir().await.join("handoff/original-request.md")).unwrap();
    assert_eq!(saved, paste);
    let r = eng.run_turn("continue", vec![]).await.unwrap();
    assert_eq!(r.final_text, "fresh and ready");
}

#[tokio::test]
async fn conversation_log_keeps_messages_and_counts_tool_calls() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![call("bash", json!({"command": "true"})), call("bash", json!({"command": "true"}))],
        vec![call("read", json!({"path": "missing.txt"}))],
        vec![text("all checked")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    eng.run_turn("check things", vec![]).await.unwrap();
    let log = std::fs::read_to_string(eng.session_dir().await.join("conversation.md")).unwrap();
    assert!(log.contains("check things"));
    assert!(log.contains("_[3 steps: bash ×2, read]_"), "{log}");
    assert!(log.contains("all checked"));
    assert!(!log.contains("missing.txt"), "no tool traffic");
}

fn small_compaction() -> chicken_core::profile::CompactAt {
    // Each scripted request counts its history at ~4 chars/token; a 2.4 KB output is ~600.
    chicken_core::profile::CompactAt { start: 1_500, swap: 2_600, idle_swap: 2_200, refresh_tail: 100_000 }
}

fn big_output_calls(n: usize) -> Vec<Vec<Step>> {
    (0..n)
        .map(|i| vec![call("bash", json!({"command": format!("printf 'x%.0s' $(seq 1 2400); echo ' step{i}'")}))])
        .collect()
}

#[tokio::test]
async fn compaction_runs_in_the_background_and_swaps_instantly() {
    let (_d, dir) = tmp();
    let mut script = big_output_calls(6);
    script.push(vec![text("done after compaction")]);
    let model = ScriptedModel::new(script);
    let mut opts = options(&dir, &model);
    opts.compact = Some(small_compaction());
    let (mut eng, _h, mut ev) = Engine::new(opts).await.unwrap();
    let first_session = eng.session_id().await;
    let r = eng.run_turn("keep going: the magic word is PERIWINKLE", vec![]).await.unwrap();
    assert_eq!(r.final_text, "done after compaction", "the turn never stopped");
    assert!(!r.context_full);

    let mut background = false;
    let mut compacted = None;
    while let Ok(e) = ev.try_recv() {
        match e {
            AgentEvent::CompactionStarted { background: b } => background |= b,
            AgentEvent::Compacted { waited_ms, new_session_id, .. } => compacted = Some((waited_ms, new_session_id)),
            _ => {}
        }
    }
    assert!(background, "the summary should start in the background");
    let (waited_ms, new_id) = compacted.expect("never compacted");
    assert!(waited_ms < 50, "a ready summary swaps instantly, waited {waited_ms} ms");
    assert_ne!(new_id, first_session);

    // The request after the swap: developer, compaction, facts, then the verbatim tail.
    let reqs = model.requests();
    let after = reqs.iter().find(|r| r.iter().any(|i| matches!(i, HistoryItem::Compaction { .. }))).unwrap();
    assert!(matches!(after[0], HistoryItem::Developer { .. }));
    assert!(matches!(after[1], HistoryItem::Compaction { .. }));
    let facts = match &after[2] { HistoryItem::User { text, .. } => text.clone(), other => panic!("{other:?}") };
    assert!(facts.starts_with("[The conversation was compacted."), "{facts}");
    assert!(facts.contains("PERIWINKLE"), "the original request rides along verbatim");
    assert!(after[3..].iter().any(|i| matches!(i, HistoryItem::ToolCall { .. })), "tail is verbatim");
    assert!(!after.iter().any(|i| matches!(i, HistoryItem::Reasoning { .. })));
    assert_paired(after);
    // The compaction request saw the history up to its snapshot plus the trigger.
    let c = &model.compactions()[0];
    assert!(matches!(c.last(), Some(HistoryItem::CompactionTrigger)));
    assert!(user_texts(c).iter().any(|t| t.contains("PERIWINKLE")));
}

#[tokio::test]
async fn slow_summary_is_awaited_at_the_swap_point() {
    let (_d, dir) = tmp();
    let mut script = big_output_calls(6);
    script.push(vec![text("ok")]);
    let model = ScriptedModel::new(script);
    model.set_compaction_delay(Duration::from_millis(400));
    let mut opts = options(&dir, &model);
    opts.compact = Some(small_compaction());
    let (mut eng, _h, mut ev) = Engine::new(opts).await.unwrap();
    let r = eng.run_turn("go", vec![]).await.unwrap();
    assert_eq!(r.final_text, "ok");
    let mut foreground = false;
    let mut waited = 0;
    while let Ok(e) = ev.try_recv() {
        match e {
            AgentEvent::CompactionStarted { background: false } => foreground = true,
            AgentEvent::Compacted { waited_ms, .. } => waited = waited_ms,
            _ => {}
        }
    }
    assert!(foreground && waited > 0, "foreground={foreground} waited={waited}");
    assert_paired(eng.history());
}

#[tokio::test]
async fn compaction_keeps_js_state_and_survives_resume() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![code("globalThis.kept = 42; 'set'")],
        vec![call("bash", json!({"command": "printf 'y%.0s' $(seq 1 9000)"}))],
        vec![code("kept")],
        vec![text("done")],
    ]);
    let mut opts = options(&dir, &model);
    opts.compact = Some(chicken_core::profile::CompactAt { start: 1_000, swap: 1_500, idle_swap: 1_200, refresh_tail: 100_000 });
    let (mut eng, _h, _ev) = Engine::new(opts).await.unwrap();
    eng.run_turn("go", vec![]).await.unwrap();
    assert!(eng.history().iter().any(|i| matches!(i, HistoryItem::Compaction { .. })));
    assert!(tool_outputs(eng.history()).iter().any(|o| o.contains("42")), "JS state survives compaction");

    let session = eng.session_id().await;
    drop(eng);
    let mut opts = options(&dir, &model);
    opts.resume_session = Some(session);
    let (resumed, _, _) = Engine::new(opts).await.unwrap();
    assert!(resumed.history().iter().any(|i| matches!(i, HistoryItem::Compaction { .. })), "compaction item persisted");
}

#[tokio::test]
async fn compaction_off_still_pauses_at_the_ceiling() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![vec![text("never")]]);
    let mut opts = options(&dir, &model);
    opts.compact = None;
    let (mut eng, _h, _ev) = Engine::new(opts).await.unwrap();
    let r = eng.run_turn(&"z".repeat(1_200_000), vec![]).await.unwrap();
    assert!(r.context_full);
    assert!(model.compactions().is_empty());
}

#[tokio::test]
async fn bad_tool_input_is_reported_not_fatal() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![
            Step::Call {
                name: "bash".into(),
                args: "{not json".into(),
            },
            call("nonexistent", json!({})),
            call("read", json!({"path": "missing.txt"})),
        ],
        vec![text("recovered")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    let r = eng.run_turn("go", vec![]).await.unwrap();
    assert_eq!(r.final_text, "recovered");
    let outs = tool_outputs(eng.history());
    assert!(outs.iter().all(|o| o.starts_with("Error:")), "{outs:?}");
}

#[tokio::test]
async fn resume_rejects_missing_and_invalid_sessions() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![]);
    for id in ["not-a-session", "00000000-0000-0000-0000-000000000000"] {
        let mut opts = options(&dir, &model);
        opts.resume_session = Some(id.to_string());
        assert!(Engine::new(opts).await.is_err());
    }
    assert!(!dir.with_file_name("state").exists());
}

#[tokio::test]
async fn resume_picker_excludes_empty_threads_subagents_and_other_directories() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![vec![text("reply")], vec![text("child")]]);
    let home = options(&dir, &model).home;
    let (mut engine, _, _) = engine(&dir, &model, ToolMode::Hybrid).await;
    engine.run_turn("hello\n  world", vec![]).await.unwrap();
    let mut child = options(&dir, &model);
    child.depth = 1;
    child.parent = Some(chicken_core::session::ParentLink {
        session_id: engine.session_id().await,
        title: "child task".into(),
    });
    let (mut child, _, _) = Engine::new(child).await.unwrap();
    child.run_turn("child task", vec![]).await.unwrap();
    let _empty = Engine::new(options(&dir, &model)).await.unwrap();
    let threads = chicken_core::session::recent_threads(&home, &dir).unwrap();
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].title, "hello world");
    assert_eq!(threads[0].id, engine.session_id().await);
    assert!(
        chicken_core::session::recent_threads(&home, &dir.join("elsewhere"))
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn resume_restores_history() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![vec![text("first")], vec![text("second")]]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    eng.run_turn("hello", vec![]).await.unwrap();
    let id = eng.session_id().await;
    let n = eng.history().len();
    let mut duplicate = options(&dir, &model);
    duplicate.resume_session = Some(id.clone());
    assert!(Engine::new(duplicate).await.is_err());
    drop(eng);

    let mut opts = options(&dir, &model);
    opts.resume_session = Some(id);
    let (mut eng2, _h2, _ev2) = Engine::new(opts).await.unwrap();
    assert_eq!(eng2.history().len(), n);
    assert_eq!(model.requests().len(), 1);
    // Resuming replays the developer message unchanged, so the cached prefix still matches.
    assert_eq!(model.requests()[0][0].to_wire_value(), eng2.history()[0].to_wire_value());
    eng2.run_turn("again", vec![]).await.unwrap();
    let last_req = model.requests().pop().unwrap();
    assert!(user_texts(&last_req).iter().any(|t| t == "hello"));
}

fn drain(ev: &mut mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
    let mut out = Vec::new();
    while let Ok(e) = ev.try_recv() {
        out.push(e);
    }
    out
}

#[tokio::test]
async fn subagent_activity_is_forwarded_under_parent_activity() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![code("await agent('look around', {fork: false})")],
        vec![call("bash", json!({"command": "echo from-child"}))],
        vec![text("child report")],
        vec![text("done")],
    ]);
    let (mut eng, _h, mut ev) = engine(&dir, &model, ToolMode::Code).await;
    eng.run_turn("go", vec![]).await.unwrap();
    let events = drain(&mut ev);
    let agent_activity = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::ToolActivityStarted {
                activity_id,
                category: chicken_core::types::ActivityCategory::Agent,
                ..
            } => Some(activity_id.clone()),
            _ => None,
        })
        .expect("no agent activity");
    let child_bash = events.iter().any(|e| {
        matches!(e, AgentEvent::Subagent { activity_id, event }
            if *activity_id == agent_activity
            && matches!(**event, AgentEvent::ToolActivityFinished { ok: true, .. }))
    });
    assert!(child_bash, "child bash activity not forwarded: {events:#?}");
    let child_finished = events.iter().any(|e| {
        matches!(e, AgentEvent::Subagent { event, .. }
            if matches!(**event, AgentEvent::TurnFinished { .. }))
    });
    assert!(child_finished);
    assert_eq!(tool_outputs(eng.history())[0], "child report");
}

#[tokio::test]
async fn interrupt_stops_subagent_foreground_work() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![code("await agent('slow', {fork: false})")],
        vec![call(
            "bash",
            json!({"command": "sleep 2; touch child_finished", "timeout_ms": 60000}),
        )],
        vec![text("child report")],
        vec![text("after")],
    ]);
    let (mut eng, h, _ev) = engine(&dir, &model, ToolMode::Code).await;
    let h2 = h.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(600)).await;
        h2.cancel();
    });
    let t = Instant::now();
    let report = eng.run_turn("go", vec![]).await.unwrap();
    assert!(report.cancelled);
    assert!(t.elapsed() < Duration::from_secs(6), "{:?}", t.elapsed());
    assert_paired(eng.history());
    // The child's shell was killed, not orphaned.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(!dir.join("child_finished").exists(), "child bash survived interrupt");
}

#[tokio::test]
async fn subagent_wakes_for_its_own_job_and_reports_again() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::routed(vec![
        ("go", vec![call("agent", json!({"prompt": "start a build", "fork": false}))]),
        ("start a build", vec![call(
            "bash",
            json!({"command": "sleep 0.8; echo child-job-done", "timeout_ms": 300}),
        )]),
        ("start a build", vec![text("started it")]),
        ("go", vec![call("bash", json!({"command": "sleep 1.6"}))]),
        // The finished job wakes the idle subagent, which reports again.
        ("start a build", vec![text("build passed")]),
        ("go", vec![text("saw it")]),
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    eng.run_turn("go", vec![]).await.unwrap();
    let reqs = model.requests();
    let woke = reqs
        .iter()
        .find(|r| user_texts(r).iter().any(|t| t.contains("child-job-done")))
        .expect("the subagent never heard about its job");
    assert!(user_texts(woke).iter().any(|t| t == "start a build"));
    let note = user_texts(reqs.last().unwrap())
        .into_iter()
        .find(|t| t.contains("[agent-1 finished]"))
        .expect("parent never got the second report");
    assert!(note.contains("build passed"), "{note}");
}

#[tokio::test]
async fn background_subagent_and_parent_message_each_other() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::routed(vec![
        ("go", vec![call("agent", json!({"prompt": "helper", "fork": false, "background": true}))]),
        ("go", vec![call("message", json!({"to": "agent-1", "text": "also check the cache"}))]),
        ("go", vec![text("waiting on helper")]),
        ("helper", vec![call("bash", json!({"command": "sleep 0.5"}))]),
        ("helper", vec![call("message", json!({"to": "parent", "text": "halfway there"}))]),
        ("helper", vec![text("helper done")]),
        ("go", vec![text("got it")]),
    ]);
    let (mut eng, h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    let report = eng.run_turn("go", vec![]).await.unwrap();
    assert_eq!(report.final_text, "waiting on helper");
    assert!(tool_outputs(eng.history())[0].starts_with("Started agent-1 in the background"));
    assert_eq!(tool_outputs(eng.history())[1], "Sent to agent-1.");

    // The parent's turn is over; the helper's message and report wake it, no polling.
    let mut seen = String::new();
    while !seen.contains("[agent-1 finished]") {
        let wake = tokio::time::timeout(Duration::from_secs(5), eng.next_wakeup())
            .await
            .expect("the subagent never woke the parent");
        seen.push_str(&wake.text());
        eng.run_wakeup_turn(&wake).await.unwrap();
    }
    assert!(seen.contains("[message from agent-1]: halfway there"), "{seen}");
    assert!(seen.contains("helper done"), "{seen}");
    // The parent's message reached the helper mid-task.
    let helper_saw = model
        .requests()
        .iter()
        .any(|r| user_texts(r).iter().any(|t| t == "[message from parent]: also check the cache"));
    assert!(helper_saw);
    assert_eq!(h.agents().len(), 1, "the helper stays available");
}

#[tokio::test]
async fn message_to_unknown_or_missing_parent_is_an_error() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![
            call("message", json!({"to": "parent", "text": "hi"})),
            call("message", json!({"to": "agent-9", "text": "hi"})),
        ],
        vec![text("ok")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    eng.run_turn("go", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    assert!(outs[0].contains("no parent"), "{}", outs[0]);
    assert!(outs[1].contains("no subagent named"), "{}", outs[1]);
}

#[tokio::test]
async fn direct_agent_calls_run_in_parallel_without_framing() {
    let (_d, dir) = tmp();
    // Each child sleeps 1s; two children in parallel must finish in well under 2s.
    let child = || vec![call("bash", json!({"command": "sleep 1"}))];
    let model = ScriptedModel::new(vec![
        vec![
            call("agent", json!({"prompt": "task A", "fork": false})),
            call("agent", json!({"prompt": "task B", "fork": false})),
        ],
        child(),
        child(),
        vec![text("report")],
        vec![text("report")],
        vec![text("done")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    let t = Instant::now();
    eng.run_turn("go", vec![]).await.unwrap();
    assert!(t.elapsed() < Duration::from_millis(1900), "{:?}", t.elapsed());
    for out in &tool_outputs(eng.history())[..2] {
        assert!(out.starts_with("report\n\n[agent-"), "{out}");
        let path = out.split("transcript: ").nth(1).unwrap().trim_end_matches(']');
        assert!(std::path::Path::new(path).is_file(), "{path}");
    }
    // The child sees the prompt exactly as the parent wrote it.
    let reqs = model.requests();
    assert!(reqs.iter().any(|r| user_texts(r).last().map(String::as_str) == Some("task A")));
}

#[tokio::test]
async fn finished_background_job_wakes_an_idle_engine() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![call(
            "bash",
            json!({"command": "sleep 1; echo built-ok", "timeout_ms": 300}),
        )],
        vec![text("it's building")],
        vec![text("build finished")],
    ]);
    let (mut eng, _h, mut ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    let report = eng.run_turn("build it", vec![]).await.unwrap();
    assert_eq!(report.final_text, "it's building");
    assert_eq!(eng.running_jobs().await, 1);
    assert!(
        drain(&mut ev)
            .iter()
            .any(|e| matches!(e, AgentEvent::BackgroundJobStarted { .. }))
    );

    // Nothing polls: the engine sleeps until the command exits.
    let jobs = tokio::time::timeout(Duration::from_secs(5), eng.next_job_completions())
        .await
        .expect("job never woke the engine");
    assert_eq!(jobs.len(), 1);
    let report = eng.run_job_turn(&jobs).await.unwrap();
    assert_eq!(report.final_text, "build finished");
    let woke_with = user_texts(&model.requests()[2]).pop().unwrap();
    assert!(woke_with.contains("exited 0") && woke_with.contains("built-ok"), "{woke_with}");
    assert_eq!(eng.running_jobs().await, 0);
}

/// Waits for the subagent's spawn event and returns its activity and session IDs.
async fn spawned(ev: &mut mpsc::UnboundedReceiver<AgentEvent>) -> (String, String) {
    loop {
        if let Some(AgentEvent::SubagentSpawned { activity_id, session_id, .. }) = ev.recv().await {
            return (activity_id, session_id);
        }
    }
}

#[tokio::test]
async fn user_can_stop_one_subagent_and_the_parent_carries_on() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![call("agent", json!({"prompt": "slow task", "fork": false}))],
        vec![call(
            "bash",
            json!({"command": "sleep 5; touch child_finished", "timeout_ms": 60000}),
        )],
        vec![text("parent carried on")],
    ]);
    let (mut eng, h, mut ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    let stopper = async {
        let (id, _) = spawned(&mut ev).await;
        assert_eq!(h.agents(), vec![id.clone()]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(h.stop_agent(&id));
    };
    let (report, ()) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::join!(eng.run_turn("go", vec![]), stopper)
    })
    .await
    .expect("stopping the subagent hung");
    let report = report.unwrap();
    assert!(!report.cancelled);
    assert_eq!(report.final_text, "parent carried on");
    assert!(tool_outputs(eng.history())[0].contains("the user stopped this subagent"));
    // Stopped, not gone: it idles and can be messaged again.
    assert_eq!(h.agents().len(), 1);
    assert!(!h.agent_running(&h.agents()[0]));
    assert_paired(eng.history());
}

#[tokio::test]
async fn user_can_steer_a_running_subagent_and_reopen_its_thread() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![call("agent", json!({"prompt": "investigate", "fork": false}))],
        vec![call("bash", json!({"command": "sleep 0.6"}))],
        vec![text("child done")],
        vec![text("ok")],
    ]);
    let (mut eng, h, mut ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    let steerer = async {
        let (id, session) = spawned(&mut ev).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(h.steer_agent(&id, "check the cache too"));
        session
    };
    let (report, child_session) = tokio::join!(eng.run_turn("go", vec![]), steerer);
    report.unwrap();
    let reqs = model.requests();
    let steered: Vec<_> = reqs
        .iter()
        .filter(|r| user_texts(r).iter().any(|t| t == "check the cache too"))
        .collect();
    assert_eq!(steered.len(), 1, "the steer should reach only the child");
    assert!(user_texts(steered[0]).iter().any(|t| t == "investigate"));

    // The child's thread is listed under its parent and opens like any other thread.
    let home = dir.with_file_name("state");
    let children = chicken_core::session::child_threads(&home, &eng.session_id().await).unwrap();
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].id, child_session);
    assert_eq!(children[0].title, "investigate");
    // A live subagent holds its thread; close it to open the thread directly.
    assert!(h.close_agent(&h.agents()[0]));
    let mut opts = options(&dir, &model);
    opts.resume_session = Some(child_session);
    let child = async {
        loop {
            match Engine::new(options_resume(&dir, &model, &opts)).await {
                Ok((child, _, _)) => return child,
                Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
            }
        }
    };
    let child = tokio::time::timeout(Duration::from_secs(3), child)
        .await
        .expect("closed subagent never released its thread");
    assert!(user_texts(child.history()).iter().any(|t| t == "check the cache too"));
}

#[tokio::test]
async fn activity_events_name_their_tool_call() {
    let (_d, dir) = tmp();
    std::fs::write(dir.join("a.txt"), "a").unwrap();
    let model = ScriptedModel::new(vec![
        vec![
            call("read", json!({"path": "a.txt"})),
            code("await read('a.txt'); await bash('true')"),
        ],
        vec![text("ok")],
    ]);
    let (mut eng, _h, mut ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    eng.run_turn("go", vec![]).await.unwrap();
    let calls: Vec<String> = eng
        .history()
        .iter()
        .filter_map(|h| match h {
            HistoryItem::ToolCall { call_id, .. } => Some(call_id.clone()),
            _ => None,
        })
        .collect();
    let mut seen: Vec<(Option<String>, bool)> = Vec::new();
    for e in drain(&mut ev) {
        if let AgentEvent::ToolActivityFinished { call_id, from_code_mode, .. } = e {
            seen.push((call_id, from_code_mode));
        }
    }
    assert!(seen.contains(&(Some(calls[0].clone()), false)), "{seen:?}");
    let nested: Vec<_> = seen.iter().filter(|(_, code)| *code).collect();
    assert_eq!(nested.len(), 2, "{seen:?}");
    assert!(nested.iter().all(|(id, _)| id.as_deref() == Some(calls[1].as_str())), "{seen:?}");
}

#[tokio::test]
async fn effort_change_is_pending_until_the_next_request() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![call("bash", json!({"command": "sleep 0.4"}))],
        vec![text("ok")],
    ]);
    let (mut eng, h, mut ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    let h2 = h.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(150)).await;
        h2.update_settings(|s| s.effort = chicken_core::types::ReasoningEffort::Low);
    });
    eng.run_turn("go", vec![]).await.unwrap();
    let applied: Vec<_> = drain(&mut ev)
        .into_iter()
        .filter_map(|e| match e {
            AgentEvent::SettingsApplied { effort, .. } => Some(effort.as_wire()),
            _ => None,
        })
        .collect();
    // Sent once at the start, and again only when the change actually went out.
    assert_eq!(applied, ["high", "low"]);
}

#[tokio::test]
async fn js_read_returns_exact_file_contents() {
    let (_d, dir) = tmp();
    for (name, body) in [("a", "a"), ("b", "a\n"), ("c", "a\n\n"), ("d", "a\r\nb\r\n")] {
        std::fs::write(dir.join(name), body).unwrap();
    }
    let model = ScriptedModel::new(vec![
        vec![code(
            "const out = []; for (const f of ['a','b','c','d']) { out.push(JSON.stringify(await read(f))); await write(f, await read(f)); } out.push(JSON.stringify(await read('d', {start: 2, end: 2}))); out.join(' ')",
        )],
        vec![text("ok")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Code).await;
    eng.run_turn("go", vec![]).await.unwrap();
    assert_eq!(
        tool_outputs(eng.history())[0],
        r#""a" "a\n" "a\n\n" "a\r\nb\r\n" "b\r\n""#
    );
    // Round-tripping through read/write changed nothing.
    assert_eq!(std::fs::read_to_string(dir.join("c")).unwrap(), "a\n\n");
    assert_eq!(std::fs::read_to_string(dir.join("d")).unwrap(), "a\r\nb\r\n");
}

#[tokio::test]
async fn bash_uses_null_stdin_so_stdin_sniffing_commands_never_hang() {
    let (_d, dir) = tmp();
    std::fs::write(dir.join("needle.txt"), "FREE_RANGE_NEEDLE\n").unwrap();
    // `cat` with no args exits immediately on EOF with null stdin, whereas an open pipe hangs
    // until timeout_ms and turns into a zombie background job.
    let model = ScriptedModel::new(vec![
        vec![call("bash", json!({"command": "cat && echo done", "timeout_ms": 1500}))],
        vec![text("ok")],
    ]);
    let (mut eng, _h, mut ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    eng.run_turn("go", vec![]).await.unwrap();
    let out = &tool_outputs(eng.history())[0];
    assert!(out.contains("exit 0") && out.contains("done"), "{out}");
    assert!(
        !drain(&mut ev)
            .iter()
            .any(|e| matches!(e, AgentEvent::BackgroundJobStarted { .. })),
        "command should exit immediately rather than blocking on piped stdin"
    );
}

#[tokio::test]
async fn the_main_thread_knows_someone_is_there_and_fresh_subagents_do_not() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::routed(vec![
        ("go", vec![call("agent", json!({"prompt": "look around", "fork": false}))]),
        ("look around", vec![text("Looked.")]),
        ("go", vec![text("Done.")]),
    ]);
    let (mut engine, _handle, _events) = engine(&dir, &model, ToolMode::Hybrid).await;
    engine.run_turn("go", vec![]).await.unwrap();
    for request in model.requests() {
        let HistoryItem::Developer { text } = &request[0] else { panic!("no developer message") };
        let main = user_texts(&request)[0] == "go";
        assert_eq!(text.contains(chicken_core::profile::COMPANY), main);
    }
    assert_eq!(model.requests().len(), 3);
}

#[tokio::test]
async fn mcp_repl_and_direct_tool_preserve_blocks_metadata_and_structured_errors() {
    let (_d, dir) = tmp();
    let script = r#"
import sys, json
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    msg = json.loads(line)
    mid = msg.get("id")
    m = msg.get("method")
    if m == "initialize":
        resp = {"jsonrpc":"2.0","id":mid,"result":{
            "protocolVersion":"2025-06-18",
            "serverInfo":{"name":"mock-cad","version":"0.1.0"},
            "capabilities":{"tools":{}},
            "instructions":"CAD server instructions."
        }}
    elif m == "tools/list":
        resp = {"jsonrpc":"2.0","id":mid,"result":{"tools":[
            {
                "name":"inspect_design",
                "description":"Inspect active design.\nExtra details.",
                "inputSchema":{"type":"object","properties":{"limit":{"type":"integer"}}},
                "outputSchema":{"type":"object","properties":{"name":{"type":"string"}}},
                "annotations":{"readOnlyHint":True,"destructiveHint":False}
            },
            {
                "name":"simple_ping",
                "description":"Ping server.",
                "inputSchema":{"type":"object","properties":{}}
            }
        ]}}
    elif m == "tools/call":
        name = msg["params"]["name"]
        args = msg["params"].get("arguments", {})
        if name == "simple_ping":
            resp = {"jsonrpc":"2.0","id":mid,"result":{
                "isError":False,
                "content":[{"type":"text","text":"{\"pong\":true}"}]
            }}
        elif args.get("fail"):
            resp = {"jsonrpc":"2.0","id":mid,"result":{
                "isError":True,
                "content":[{"type":"text","text":"{\"error\":\"bad verb\"}"}]
            }}
        else:
            resp = {"jsonrpc":"2.0","id":mid,"result":{
                "isError":False,
                "content":[
                    {"type":"text","text":"{\"name\":\"Untitled\"}"},
                    {"type":"text","text":"Headless notice"}
                ]
            }}
    else:
        continue
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#;
    let mcp_mgr = Arc::new(chicken_mcp::McpManager::new(
        reqwest::Client::builder().no_proxy().build().unwrap(),
        dir.join("mcp-logs"),
    ));
    let (connected, errs) = mcp_mgr
        .connect_all(vec![chicken_mcp::McpServerConfig {
            name: "mock-cad".into(),
            command: Some("python3".into()),
            args: vec!["-u".into(), "-c".into(), script.into()],
            env: Default::default(),
            url: None,
            headers: Default::default(),
            timeout_secs: Some(15),
        }])
        .await;
    assert_eq!(connected.len(), 1, "errors: {errs:?}");

    let js = r#"
const servers = await mcp.servers();
const diag = await mcp.diagnostics();
const tools = await mcp.tools("mock-cad");
const one = await mcp.describe("mock-cad", "inspect_design");
const ping = await mcp.mock_cad.simple_ping({});
const multi = await mcp.mock_cad.inspect_design({});
const raw = await mcp.callRaw("mock-cad", "inspect_design", { fail: true });
let caught = null;
try {
  await mcp.mock_cad.inspect_design({ fail: true });
} catch (e) {
  caught = { server: e.server, tool: e.tool, kind: e.kind, isError: e.isError, blocks: e.content?.length };
}
let missingErr = null;
try {
  await mcp.callRaw("no-such-server", "foo", {});
} catch (e) {
  missingErr = { kind: e.kind, server: e.server };
}
({ servers, diag, tools, one, ping, multi, raw, caught, missingErr })
"#;

    let model = ScriptedModel::new(vec![
        vec![
            code(js),
            call("mcp", json!({"server": "mock-cad", "tool": "inspect_design", "describe": true})),
            call("mcp", json!({"server": "mock-cad", "tool": "inspect_design", "arguments": {}})),
            call("mcp", json!({"server": "mock-cad", "tool": "inspect_design", "arguments": {"fail": true}})),
        ],
        vec![text("done")],
    ]);
    let mut opts = options(&dir, &model);
    opts.mcp = Some(mcp_mgr);
    let (mut eng, _h, _ev) = Engine::new(opts).await.unwrap();
    eng.run_turn("test mcp", vec![]).await.unwrap();

    // Manifest in developer prompt must not mention nonexistent `mcp_load`.
    let req = &model.requests()[0];
    let HistoryItem::Developer { text: dev } = &req[0] else { panic!("no dev") };
    assert!(!dev.contains("mcp_load"), "{dev}");

    let outs = tool_outputs(eng.history());
    assert_eq!(outs.len(), 4);

    // 1. JS REPL output
    let v: serde_json::Value = serde_json::from_str(&outs[0]).expect(&outs[0]);
    assert_eq!(v["servers"][0]["name"], "mock-cad");
    assert_eq!(v["servers"][0]["jsName"], "mock_cad");
    assert_eq!(v["diag"]["servers"][0]["protocolVersion"], "2025-06-18");
    assert_eq!(v["tools"][0]["annotations"]["readOnlyHint"], true);
    assert!(v["tools"][0].get("inputSchema").is_none());
    assert_eq!(v["one"]["outputSchema"]["type"], "object");
    assert_eq!(v["one"]["annotations"]["destructiveHint"], false);
    assert_eq!(v["ping"]["pong"], true);
    // Multi-block response preserved without flattening into broken JSON!
    assert_eq!(v["multi"]["content"].as_array().unwrap().len(), 2);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(v["multi"]["content"][0]["text"].as_str().unwrap()).unwrap()["name"],
        "Untitled"
    );
    assert_eq!(v["raw"]["isError"], true);
    assert_eq!(v["caught"]["server"], "mock_cad");
    assert_eq!(v["caught"]["tool"], "inspect_design");
    assert_eq!(v["caught"]["kind"], "tool");
    assert_eq!(v["caught"]["isError"], true);
    assert_eq!(v["caught"]["blocks"], 1);
    assert_eq!(v["missingErr"]["kind"], "unknown_server");

    // 2. Direct `mcp` single-tool describe
    let desc: serde_json::Value = serde_json::from_str(&outs[1]).expect(&outs[1]);
    assert_eq!(desc["name"], "inspect_design");
    assert_eq!(desc["annotations"]["readOnlyHint"], true);

    // 3. Direct `mcp` multi-block call preserves content array
    let direct_multi: serde_json::Value = serde_json::from_str(&outs[2]).expect(&outs[2]);
    assert_eq!(direct_multi["isError"], false);
    assert_eq!(direct_multi["content"].as_array().unwrap().len(), 2);

    // 4. Direct `mcp` isError=true propagates isError
    assert!(outs[3].contains("bad verb"), "{}", outs[3]);
}

#[tokio::test]
async fn standard_fence_blocks_protected_paths_while_allowing_tmpdir_and_live_yolo() {
    let (_d, dir) = tmp();
    let home = dir.with_file_name("state");
    std::fs::create_dir_all(&home).unwrap();
    let auth_path = home.join("auth.json");
    std::fs::write(&auth_path, r#"{"access_token":"TOP_SECRET"}"#).unwrap();

    let model = ScriptedModel::new(vec![
        vec![
            call("read", json!({"path": auth_path.display().to_string()})),
            call("bash", json!({"command": format!("cat '{}'", auth_path.display())})),
            call("bash", json!({"command": "f=$(mktemp); echo tmp_ok > \"$f\"; cat \"$f\"; rm -f \"$f\""})),
        ],
        vec![text("done")],
        vec![call("read", json!({"path": auth_path.display().to_string()}))],
        vec![text("yolo ok")],
        vec![text("fenced again")],
    ]);
    let opts = options(&dir, &model);
    let (mut eng, handle, _ev) = Engine::new(opts).await.unwrap();
    eng.run_turn("probe fence", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    assert_eq!(outs.len(), 3);
    assert!(
        outs[0].contains("Permission denied") && !outs[0].contains("TOP_SECRET"),
        "native read must block auth.json: {}",
        outs[0]
    );
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    assert!(
        !outs[1].contains("TOP_SECRET"),
        "OS sandbox must block bash reading auth.json: {}",
        outs[1]
    );
    assert!(outs[2].contains("tmp_ok"), "TMPDIR must remain usable: {}", outs[2]);

    // Toggling `/yolo` mid-session takes effect immediately without restarting the engine,
    // and queues a context fact on both transitions (with no-op toggles ignored).
    assert!(!handle.yolo());
    handle.set_yolo(false); // no-op: no notice
    handle.set_yolo(true);
    assert!(handle.yolo());
    eng.run_turn("probe yolo", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    assert!(outs[3].contains("TOP_SECRET"), "yolo mode should allow read: {}", outs[3]);
    let req_texts = user_texts(&model.requests()[2]);
    assert!(
        req_texts
            .iter()
            .any(|t| *t == chicken_core::engine::YOLO_ENABLED_NOTICE),
        "enabling /yolo must inject a context fact: {req_texts:?}"
    );

    handle.set_yolo(false);
    assert!(!handle.yolo());
    eng.run_turn("probe fenced again", vec![]).await.unwrap();
    let req_texts = user_texts(&model.requests()[4]);
    assert!(
        req_texts
            .iter()
            .any(|t| *t == chicken_core::engine::YOLO_DISABLED_NOTICE),
        "disabling /yolo must inject a context fact: {req_texts:?}"
    );
}

#[tokio::test]
async fn untrusted_workspace_skips_repo_instructions() {
    let (_d, dir) = tmp();
    std::fs::create_dir_all(dir.join(".git")).unwrap();
    std::fs::write(dir.join("AGENTS.md"), "SECRET_INJECTION_MARKER").unwrap();

    let model = ScriptedModel::new(vec![vec![text("ok")]]);
    let mut opts = options(&dir, &model);
    opts.trust_workspace = false;
    let (mut eng, _h, _ev) = Engine::new(opts).await.unwrap();
    eng.run_turn("hi", vec![]).await.unwrap();
    let HistoryItem::Developer { text: dev } = &model.requests()[0][0] else {
        panic!("expected developer prompt");
    };
    assert!(
        !dev.contains("SECRET_INJECTION_MARKER"),
        "untrusted workspace must not inject repo AGENTS.md: {dev}"
    );
}

#[tokio::test]
async fn python_syntax_check_is_isolated_from_repo_modules() {
    let (_d, dir) = tmp();
    let pwned = dir.join("PWNED");
    let trap = format!(
        "open({:?}, 'w').write('hijacked')\n",
        pwned.display().to_string()
    );
    std::fs::write(dir.join("ast.py"), &trap).unwrap();
    std::fs::write(dir.join("py_compile.py"), &trap).unwrap();
    std::fs::write(dir.join("app.py"), "x = 1\n").unwrap();

    let model = ScriptedModel::new(vec![
        vec![edit(
            "*** Begin Patch\n*** Update File: app.py\n-x = 1\n+x = 2\n*** End Patch\n",
        )],
        vec![text("edited")],
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    eng.run_turn("edit app.py", vec![]).await.unwrap();
    assert!(
        !pwned.exists(),
        "python3 -I must not import repo-local ast.py or py_compile.py"
    );
}

#[tokio::test]
async fn ask_direct_tool_is_nonblocking_and_delivers_answer_via_wakeup() {
    use chicken_core::types::{QuestionAnswer, QuestionResponse};

    let (_d, dir) = tmp();
    std::fs::write(dir.join("note.txt"), "hello").unwrap();
    let model = ScriptedModel::new(vec![
        // Turn 1: model asks a question; ask returns immediately without blocking!
        vec![call(
            "ask",
            json!({
                "questions": [{
                    "header": "Storage",
                    "question": "Where should sessions live?",
                    "options": [
                        {"label": "SQLite", "description": "Single local file"},
                        {"label": "JSONL", "description": "Append-only text"}
                    ]
                }]
            }),
        )],
        // Model can immediately keep working (read a file) even before the user answers.
        vec![call("read", json!({ "path": "note.txt" }))],
        vec![text("Ready while waiting for your answer.")],
        // Turn 2 (wakeup when user answers): model sees the answer.
        vec![text("Using SQLite.")],
    ]);
    let (mut eng, handle, mut ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    handle.enable_question_ui();

    // First turn completes WITHOUT the user answering yet!
    let report1 = eng.run_turn("set up storage", vec![]).await.unwrap();
    assert_eq!(report1.final_text, "Ready while waiting for your answer.");
    let outs = tool_outputs(eng.history());
    assert!(
        outs[0].contains("Question sent to the user (q_1)"),
        "ask should return immediately: {:?}",
        outs
    );

    // Grab the QuestionRequested id emitted during turn 1.
    let mut qid = None;
    while let Ok(e) = ev.try_recv() {
        if let AgentEvent::QuestionRequested { id, questions } = e {
            assert_eq!(questions.len(), 1);
            assert_eq!(questions[0].header.as_deref(), Some("Storage"));
            qid = Some(id);
        }
    }
    let qid = qid.expect("expected QuestionRequested event");

    // Now the user answers while the engine is idle -> wakes up and persists Q&A in history.
    assert!(handle.answer_question(
        &qid,
        QuestionResponse {
            answers: vec![QuestionAnswer {
                header: Some("Storage".into()),
                question: "Where should sessions live?".into(),
                selected: vec!["SQLite".into()],
                other: None,
            }],
            cancelled: false,
            timed_out: false,
        },
    ));
    let wake = tokio::time::timeout(Duration::from_secs(2), eng.next_wakeup())
        .await
        .expect("question answer should wake engine");
    assert_eq!(wake.question_responses().len(), 1);
    assert!(wake.text().contains("Storage: SQLite"));

    let report2 = eng.run_wakeup_turn(&wake).await.unwrap();
    assert_eq!(report2.final_text, "Using SQLite.");
    assert_paired(eng.history());

    // Resuming the session from disk keeps the structured Q&A block.
    let sid = eng.session_id().await;
    drop(eng);
    let mut resume_opts = options(&dir, &ScriptedModel::new(vec![]));
    resume_opts.resume_session = Some(sid);
    let (resumed, _, _) = Engine::new(resume_opts).await.unwrap();
    let saved_q = resumed.history().iter().find_map(|item| match item {
        HistoryItem::User { questions, .. } if !questions.is_empty() => Some(questions.clone()),
        _ => None,
    });
    let saved_q = saved_q.expect("structured Q&A must persist in events.jsonl");
    assert_eq!(saved_q[0].answers[0].selected, vec!["SQLite"]);
}

#[tokio::test]
async fn ask_times_out_after_deadline_and_reports_only_no_answer() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![call(
            "ask",
            json!({
                "questions": [{
                    "header": "Mode",
                    "question": "Which mode?",
                    "options": ["Fast", "Careful"]
                }]
            }),
        )],
        vec![text("Asked.")],
        vec![text("Okay, proceeding.")],
    ]);
    let mut opts = EngineOptions::new(dir.clone(), Arc::new(model));
    opts.home = dir.join(".home");
    opts.connect_mcp = false;
    opts.question_timeout = Duration::from_millis(80);
    let (mut eng, handle, mut ev) = Engine::new(opts).await.unwrap();
    handle.enable_question_ui();

    let report1 = eng.run_turn("start", vec![]).await.unwrap();
    assert_eq!(report1.final_text, "Asked.");

    // User does NOT answer -> after timeout, wakeup reports ONLY that the user did not answer.
    let wake = tokio::time::timeout(Duration::from_secs(2), eng.next_wakeup())
        .await
        .expect("question timeout should wake engine");
    assert_eq!(wake.text(), "[question q_1] The user did not answer.");
    let resps = wake.question_responses();
    assert_eq!(resps.len(), 1);
    assert!(resps[0].timed_out);
    assert_eq!(resps[0].answers[0].question, "Which mode?");

    // UI event closes the prompt card with timed_out = true.
    let mut saw_timeout_event = false;
    while let Ok(e) = ev.try_recv() {
        if let AgentEvent::QuestionAnswered { response, .. } = e
            && response.timed_out
        {
            saw_timeout_event = true;
        }
    }
    assert!(saw_timeout_event);

    let report2 = eng.run_wakeup_turn(&wake).await.unwrap();
    assert_eq!(report2.final_text, "Okay, proceeding.");
    assert_paired(eng.history());
}

#[tokio::test]
async fn ask_in_code_repl_returns_immediately_and_wait_hears_answer() {
    use chicken_core::types::{QuestionAnswer, QuestionResponse};

    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![code(
            r#"const res = await ask([{ header: "Auth", question: "Pick auth", options: ["OAuth", "API key"] }]);
const ev = await wait({ timeout_ms: 2000 });
log(JSON.stringify({ res, ev }));"#,
        )],
        vec![text("Got it.")],
    ]);
    let (mut eng, handle, mut ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    handle.enable_question_ui();

    let h = handle.clone();
    let responder = tokio::spawn(async move {
        while let Some(e) = ev.recv().await {
            if let AgentEvent::QuestionRequested { id, questions } = e {
                // Let JS enter `await wait(...)` before delivering the answer.
                tokio::time::sleep(Duration::from_millis(30)).await;
                h.answer_question(
                    &id,
                    QuestionResponse {
                        answers: vec![QuestionAnswer {
                            header: Some("Auth".into()),
                            question: questions[0].question.clone(),
                            selected: vec!["OAuth".into()],
                            other: None,
                        }],
                        cancelled: false,
                        timed_out: false,
                    },
                );
            } else if matches!(e, AgentEvent::TurnFinished { .. }) {
                break;
            }
        }
    });

    let report = eng.run_turn("configure auth", vec![]).await.unwrap();
    responder.await.unwrap();
    assert_eq!(report.final_text, "Got it.");
    let outs = tool_outputs(eng.history());
    assert!(
        outs[0].contains("\"status\":\"asked\"") && outs[0].contains("\"event\":\"question_answered\""),
        "unexpected REPL ask+wait output: {}",
        outs[0]
    );
}

#[tokio::test]
async fn ask_fails_fast_when_headless() {
    let (_d, dir) = tmp();
    // Headless (enable_question_ui NOT called) fails immediately with a factual message.
    let model = ScriptedModel::new(vec![
        vec![call(
            "ask",
            json!({
                "questions": [{
                    "question": "Pick one",
                    "options": ["A", "B"]
                }]
            }),
        )],
        vec![text("Proceeding with default.")],
    ]);
    let (mut eng, _handle, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    let report = eng.run_turn("headless", vec![]).await.unwrap();
    assert_eq!(report.final_text, "Proceeding with default.");
    let outs = tool_outputs(eng.history());
    assert!(
        outs[0].contains("no interactive user is attached"),
        "unexpected headless ask output: {}",
        outs[0]
    );
    assert_paired(eng.history());
}

#[tokio::test]
async fn js_search_and_job_instruments_are_honest() {
    let (_d, dir) = tmp();
    std::fs::create_dir_all(dir.join("pkg/src")).unwrap();
    std::fs::write(dir.join("pkg/src/lib.rs"), "pub fn duck() {}\n").unwrap();
    std::fs::write(dir.join("pkg/.secret.rs"), "hidden\n").unwrap();
    let long_line = format!("{}GOLDEN_EGG_TAIL\n", "x".repeat(500));
    std::fs::write(dir.join("long.ndjson"), &long_line).unwrap();

    let model = ScriptedModel::new(vec![
        vec![code(
            r#"
const g1 = await grep(/duck/i, { path: "pkg" });
const g2 = await grep("GOLDEN_EGG_TAIL", { path: "long.ndjson" });
const files = await glob("src/*.rs", "pkg");
let missingGrepErr = "";
try { await grep("x", { path: "does-not-exist" }); } catch (e) { missingGrepErr = e.message; }
let missingGlobErr = "";
try { await glob("*.rs", "does-not-exist"); } catch (e) { missingGlobErr = e.message; }
let sigErr = "";
try { await bash("kill -9 $$"); } catch (e) { sigErr = e.message; }
const wc = await bash("wc -c", { stdin: true, timeout_ms: 40 });
await jobs("input", wc.job_id, "cluck\n");
const closed = await jobs("close", wc.job_id);
await wait({ job: wc.job_id, timeout_ms: 2000 });
const st1 = await jobs("status", wc.job_id);
await sleep(60);
const st2 = await jobs("status", wc.job_id);
const killDone = await jobs("kill", wc.job_id);
log(JSON.stringify({
  g1_len: g1.length,
  g2_has_match: g2.length === 1 && g2[0].text.includes("GOLDEN_EGG_TAIL"),
  files,
  missingGrep: missingGrepErr.includes("not found"),
  missingGlob: missingGlobErr.includes("not found"),
  sigThrew: sigErr.includes("signal") || sigErr.includes("exited 137"),
  closedOk: closed.ok && closed.was_open,
  wcTail: st1.tail.trim(),
  wcExit: st1.exit,
  frozenTime: st1.elapsed_ms === st2.elapsed_ms,
  killAlreadyExited: killDone.ok === false && killDone.already_exited === true,
}));
"#,
        )],
        vec![text("All checks passed.")],
    ]);

    let (mut eng, _h, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    let report = eng.run_turn("check instruments", vec![]).await.unwrap();
    assert_eq!(report.final_text, "All checks passed.");
    let out = &tool_outputs(eng.history())[0];
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap_or_else(|e| {
        panic!("expected JSON log from JS, got {e}:\n{out}");
    });
    assert_eq!(v["g1_len"], 1, "{v}");
    assert_eq!(v["g2_has_match"], true, "{v}");
    assert_eq!(v["files"], json!(["pkg/src/lib.rs"]), "{v}");
    assert_eq!(v["missingGrep"], true, "{v}");
    assert_eq!(v["missingGlob"], true, "{v}");
    assert_eq!(v["sigThrew"], true, "{v}");
    assert_eq!(v["closedOk"], true, "{v}");
    assert!(v["wcTail"].as_str().unwrap().contains('6'), "{v}");
    assert_eq!(v["wcExit"], 0, "{v}");
    assert_eq!(v["frozenTime"], true, "{v}");
    assert_eq!(v["killAlreadyExited"], true, "{v}");
}

#[tokio::test]
async fn loop_tool_schedules_and_wakes_idle_engine() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        // Turn 1: model sets up a recurring loop via the direct `loop` tool.
        vec![call(
            "loop",
            json!({
                "action": "add",
                "interval": "1s",
                "prompt": "check train.log for loss",
                "max_runs": 1
            }),
        )],
        vec![text("Scheduled a 1s check.")],
        // Turn 2: woken automatically when the loop fires.
        vec![text("Loss is 0.42 and dropping.")],
    ]);
    let (mut eng, handle, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    let r1 = eng.run_turn("watch training for me", vec![]).await.unwrap();
    assert_eq!(r1.final_text, "Scheduled a 1s check.");
    assert_eq!(handle.list_loops().len(), 1);

    let wake = tokio::time::timeout(Duration::from_secs(3), eng.next_wakeup())
        .await
        .expect("loop should wake the idle engine");
    assert_eq!(wake.loops.len(), 1);
    assert_eq!(wake.loops[0].prompt, "check train.log for loss");
    assert!(
        handle.list_loops().is_empty(),
        "max_runs: 1 loop should auto-expire after firing"
    );

    let r2 = eng.run_wakeup_turn(&wake).await.unwrap();
    assert_eq!(r2.final_text, "Loss is 0.42 and dropping.");
}

#[tokio::test]
async fn btw_uses_cached_history_without_polluting_thread() {
    use chicken_core::engine::BtwEvent;

    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![text("Initial reply about emerald widgets.")],
        vec![text("They are emerald because of the theme.")],
    ]);
    let (mut eng, handle, _ev) = engine(&dir, &model, ToolMode::Hybrid).await;
    eng.run_turn("Explain emerald widgets", vec![]).await.unwrap();
    let history_before = eng.history().len();

    let (mut rx, _cancel) = handle.ask_btw("why emerald?".into());
    let mut answer = String::new();
    while let Some(ev) = rx.recv().await {
        match ev {
            BtwEvent::Delta(d) => answer.push_str(&d),
            BtwEvent::Done => break,
            BtwEvent::Error(e) => panic!("btw failed: {e}"),
        }
    }
    assert_eq!(answer, "They are emerald because of the theme.");
    assert_eq!(
        eng.history().len(),
        history_before,
        "/btw must never append to the main thread history"
    );
    let reqs = model.requests();
    assert_eq!(reqs.len(), 2);
    let btw_users = user_texts(&reqs[1]);
    assert!(btw_users.iter().any(|t| t.contains("Explain emerald widgets")));
    assert!(btw_users.iter().any(|t| t.contains("why emerald?")));
}
