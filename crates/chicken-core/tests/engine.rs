//! End-to-end engine tests against the scripted model: real tools, real QuickJS, real shell.

use chicken_core::engine::{Engine, EngineHandle, EngineOptions};
use chicken_core::testing::{ScriptedModel, Step, call, code, edit, text};
use chicken_core::types::{AgentEvent, HistoryItem, QuestionAnswer, QuestionResponse};
use serde_json::json;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

fn options_resume(dir: &Path, model: &ScriptedModel, id: &str) -> EngineOptions {
    let mut opts = options(dir, model);
    opts.resume_session = Some(id.to_owned());
    opts
}

fn manual_options(dir: &Path, model: &ScriptedModel) -> EngineOptions {
    let mut opts = options(dir, model);
    opts.compact = None; // manual mode: pause at the ceiling and let the user choose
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
) -> (Engine, EngineHandle, mpsc::UnboundedReceiver<AgentEvent>) {
    Engine::new(options(dir, model)).await.unwrap()
}

async fn outputs(dir: &Path, model: &ScriptedModel, prompt: &str) -> Vec<String> {
    let (mut eng, _h, _ev) = engine(dir, model).await;
    eng.run_turn(prompt, vec![]).await.unwrap();
    tool_outputs(eng.history())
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

fn subagent_messages(requests: &[Vec<HistoryItem>], task: &str) -> Vec<String> {
    requests[1..3].iter().map(|r| user_texts(r))
        .find(|messages| messages.iter().any(|t| t.contains(task)))
        .unwrap_or_else(|| panic!("missing subagent request for {task}"))
}

fn tmp() -> (tempfile::TempDir, PathBuf) {
    let d = tempfile::tempdir().unwrap();
    let p = d.path().canonicalize().unwrap().join("workspace");
    std::fs::create_dir(&p).unwrap();
    (d, p)
}

/// Every tool call in history must have exactly one output (the API rejects anything else).
fn assert_paired(history: &[HistoryItem]) {
    for item in history {
        let HistoryItem::ToolCall { call_id: c, .. } = item else { continue };
        let n = history
            .iter()
            .filter(|h| matches!(h, HistoryItem::ToolOutput { call_id, .. } if call_id == c))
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
    let (mut eng, _h, _ev) = engine(&dir, &model).await;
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
    let outs = outputs(&dir, &model, "go").await;
    assert_eq!(std::fs::read_to_string(dir.join("a.txt")).unwrap(), "a\n");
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
    let outs = outputs(&dir, &model, "go").await;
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
    let outs = outputs(&dir, &model, "go").await;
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
    let (mut eng, h, _ev) = engine(&dir, &model).await;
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
    let (mut eng, h, mut events) = engine(&dir, &model).await;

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

async fn steered_answer(eng: &mut Engine, steer: impl Future<Output = ()>) -> String {
    let (report, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(eng.run_turn("go", vec![]), steer)
    }).await.expect("turn or steer stalled");
    report.unwrap().final_text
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
    let (mut eng, h, mut events) = engine(&dir, &model).await;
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
    assert_eq!(steered_answer(&mut eng, steer).await, "done");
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
    let (mut eng, h, mut events) = engine(&dir, &model).await;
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
    assert_eq!(steered_answer(&mut eng, steer).await, "received");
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
    let (mut eng, h, mut events) = engine(&dir, &model).await;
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
    assert_eq!(steered_answer(&mut eng, steer).await, "handled late steer");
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
    let outs = outputs(&dir, &model, "go").await;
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
    let outs = outputs(&dir, &model, "change").await;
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
    let outs = outputs(&dir, &model, "go").await;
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
    let outs = outputs(&dir, &model, "go").await;
    assert_eq!(outs[0], "report one | report two");
    // The forked subagent saw the parent's conversation; the fresh one did not.
    let reqs = model.requests();
    assert!(subagent_messages(&reqs, "task B").iter().any(|t| t == "go"));
    assert!(!subagent_messages(&reqs, "task A").iter().any(|t| t == "go"));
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
    let (mut eng, _h, mut ev) = engine(&dir, &model).await;
    let first_session = eng.session_id().await;

    // Message 1 is casual; Message 2 is the real task. Both must survive verbatim
    // even when a second manual compaction follows without any new messages.
    let prompts = [
        "How does this harness make you feel?",
        "Compare both harnesses. Keep my tree untouched.",
    ];
    for prompt in prompts {
        eng.run_turn(prompt, vec![]).await.unwrap();
    }
    for pass in 1..=2 {
        eng.compact().await.unwrap();
        assert_ne!(eng.session_id().await, first_session);
        let facts = user_texts(eng.history()).remove(0);
        for prompt in prompts {
            assert!(facts.contains(prompt), "compaction {pass} lost {prompt:?}: {facts}");
        }
        assert!(drain(&mut ev).iter().any(|e| matches!(e, AgentEvent::Compacted { .. })));
    }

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
    let (mut eng, _h, _ev) = engine(&dir, &model).await;
    eng.run_turn("parent context", vec![]).await.unwrap();
    let reqs = model.requests();
    let fresh_msgs = subagent_messages(&reqs, "fresh task");
    assert!(fresh_msgs[0].contains("<agent>"), "{fresh_msgs:?}");
    assert!(fresh_msgs[0].contains("parent: main"), "{fresh_msgs:?}");
    assert!(fresh_msgs[0].contains("communicate_with_parent: message(\"parent\", ...)"), "{fresh_msgs:?}");
    assert!(fresh_msgs[0].contains("javascript_context: independent"), "{fresh_msgs:?}");
    assert_eq!(fresh_msgs.last().unwrap(), "fresh task");

    let forked_msgs = subagent_messages(&reqs, "forked task");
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
    let outs = outputs(&dir, &model, "test stdin").await;
    let out: serde_json::Value = serde_json::from_str(&outs[0]).unwrap();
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
    let outs = outputs(&dir, &model, "test wait").await;
    let out: serde_json::Value = serde_json::from_str(&outs[0]).unwrap();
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
    let mut opts = manual_options(&dir, &model);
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
    let (mut eng, _h, mut ev) = Engine::new(manual_options(&dir, &model)).await.unwrap();
    let paste = "z".repeat(1_200_000);
    let r = eng.run_turn(&paste, vec![]).await.unwrap();
    assert!(r.context_full && !r.cancelled);
    assert!(model.requests().is_empty(), "nothing may be sent past the ceiling");
    assert!(drain(&mut ev).into_iter().any(|e| {
        matches!(e, AgentEvent::ContextFull { estimated_tokens, .. } if estimated_tokens > 272_000)
    }));
    // The user chooses to pay for it.
    eng.allow_past_ceiling();
    let r = eng.run_turn("go on", vec![]).await.unwrap();
    assert_eq!(r.final_text, "read it");
}

#[tokio::test]
async fn compact_clips_huge_original_request_and_saves_in_full() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![vec![text("fresh and ready")]]);
    let (mut eng, _h, _ev) = Engine::new(manual_options(&dir, &model)).await.unwrap();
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
    let (mut eng, _h, _ev) = engine(&dir, &model).await;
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
    let (resumed, _, _) = Engine::new(options_resume(&dir, &model, &session)).await.unwrap();
    assert!(resumed.history().iter().any(|i| matches!(i, HistoryItem::Compaction { .. })), "compaction item persisted");
}

#[tokio::test]
async fn compaction_off_still_pauses_at_the_ceiling() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![vec![text("never")]]);
    let (mut eng, _h, _ev) = Engine::new(manual_options(&dir, &model)).await.unwrap();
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
    let (mut eng, _h, _ev) = engine(&dir, &model).await;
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
        assert!(Engine::new(options_resume(&dir, &model, id)).await.is_err());
    }
    assert!(!dir.with_file_name("state").exists());
}

#[tokio::test]
async fn resume_picker_excludes_empty_threads_subagents_and_other_directories() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![vec![text("reply")], vec![text("child")]]);
    let home = options(&dir, &model).home;
    let (mut engine, _, _) = engine(&dir, &model).await;
    engine.run_turn("hello\n  world", vec![]).await.unwrap();
    let mut child = options(&dir, &model);
    child.depth = 1;
    let parent_sid = engine.session_id().await;
    child.parent = Some(chicken_core::session::ParentLink {
        session_id: parent_sid.clone(),
        parent_chain: parent_sid,
        name: "agent-1".into(),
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
    let (mut eng, _h, _ev) = engine(&dir, &model).await;
    eng.run_turn("hello", vec![]).await.unwrap();
    let id = eng.session_id().await;
    let n = eng.history().len();
    assert!(Engine::new(options_resume(&dir, &model, &id)).await.is_err());
    drop(eng);

    let (mut eng2, _h2, _ev2) = Engine::new(options_resume(&dir, &model, &id)).await.unwrap();
    assert_eq!(eng2.history().len(), n);
    assert_eq!(model.requests().len(), 1);
    // Resuming replays the developer message unchanged, so the cached prefix still matches.
    assert_eq!(model.requests()[0][0].to_wire_value(), eng2.history()[0].to_wire_value());
    eng2.run_turn("again", vec![]).await.unwrap();
    let last_req = model.requests().pop().unwrap();
    assert!(user_texts(&last_req).iter().any(|t| t == "hello"));
}

fn drain(ev: &mut mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
    std::iter::from_fn(|| ev.try_recv().ok()).collect()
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
    let (mut eng, _h, mut ev) = engine(&dir, &model).await;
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
    let (mut eng, h, _ev) = engine(&dir, &model).await;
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
        // The finished job wakes the idle subagent, which messages its parent.
        ("start a build", vec![call("message", json!({"to": "parent", "text": "build passed"}))]),
        ("start a build", vec![text("done")]),
        ("go", vec![text("saw it")]),
    ]);
    let (mut eng, _h, _ev) = engine(&dir, &model).await;
    eng.run_turn("go", vec![]).await.unwrap();
    let reqs = model.requests();
    let woke = reqs
        .iter()
        .find(|r| user_texts(r).iter().any(|t| t.contains("child-job-done")))
        .expect("the subagent never heard about its job");
    assert!(user_texts(woke).iter().any(|t| t == "start a build"));
    let note = user_texts(reqs.last().unwrap())
        .into_iter()
        .find(|t| t.contains("[message from agent-1]"))
        .expect("parent never got the second message");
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
        ("helper", vec![text("helper internal closing note")]),
        ("go", vec![text("got it")]),
    ]);
    let (mut eng, h, _ev) = engine(&dir, &model).await;
    let report = eng.run_turn("go", vec![]).await.unwrap();
    assert_eq!(report.final_text, "waiting on helper");
    assert!(tool_outputs(eng.history())[0].starts_with("Started agent-1 in the background"));
    assert_eq!(tool_outputs(eng.history())[1], "Sent to agent-1.");

    // Pure message("parent", ...) model: only the explicit message wakes the parent,
    // with no duplicate `[agent-1 finished]` report when the subagent goes idle.
    let wake = tokio::time::timeout(Duration::from_secs(5), eng.next_wakeup())
        .await
        .expect("the subagent never woke the parent");
    let seen = wake.text();
    eng.run_wakeup_turn(&wake).await.unwrap();
    assert!(seen.contains("[message from agent-1]: halfway there"), "{seen}");
    assert!(!seen.contains("[agent-1 finished]"), "must not emit duplicate final report: {seen}");
    assert!(!seen.contains("helper internal closing note"), "{seen}");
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
    let outs = outputs(&dir, &model, "go").await;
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
    let (mut eng, _h, _ev) = engine(&dir, &model).await;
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
    let (mut eng, _h, mut ev) = engine(&dir, &model).await;
    let report = eng.run_turn("build it", vec![]).await.unwrap();
    assert_eq!(report.final_text, "it's building");
    assert_eq!(eng.running_jobs().await, 1);
    assert!(
        drain(&mut ev)
            .iter()
            .any(|e| matches!(e, AgentEvent::BackgroundJobStarted { .. }))
    );

    // Nothing polls: the engine sleeps until the command exits.
    let wake = tokio::time::timeout(Duration::from_secs(5), eng.next_wakeup())
        .await
        .expect("job never woke the engine");
    assert_eq!(wake.jobs.len(), 1);
    let report = eng.run_wakeup_turn(&wake).await.unwrap();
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
    let (mut eng, h, mut ev) = engine(&dir, &model).await;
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
    let (mut eng, h, mut ev) = engine(&dir, &model).await;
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
    let child = async {
        loop {
            match Engine::new(options_resume(&dir, &model, &child_session)).await {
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
    let (mut eng, _h, mut ev) = engine(&dir, &model).await;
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
    let (mut eng, h, mut ev) = engine(&dir, &model).await;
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
    let outs = outputs(&dir, &model, "go").await;
    assert_eq!(
        outs[0],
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
    let (mut eng, _h, mut ev) = engine(&dir, &model).await;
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
    let (mut engine, _handle, _events) = engine(&dir, &model).await;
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
    let (mut eng, _h, _ev) = engine(&dir, &model).await;
    eng.run_turn("edit app.py", vec![]).await.unwrap();
    assert!(
        !pwned.exists(),
        "python3 -I must not import repo-local ast.py or py_compile.py"
    );
}

fn answer(header: &str, question: &str, selected: &str) -> QuestionResponse {
    QuestionResponse {
        answers: vec![QuestionAnswer {
            header: Some(header.into()),
            question: question.into(),
            selected: vec![selected.into()],
            other: None,
        }],
        cancelled: false,
        timed_out: false,
    }
}

#[tokio::test]
async fn ask_direct_tool_is_nonblocking_and_delivers_answer_via_wakeup() {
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
    let (mut eng, handle, mut ev) = engine(&dir, &model).await;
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
        answer("Storage", "Where should sessions live?", "SQLite"),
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
    let resume_opts = options_resume(&dir, &ScriptedModel::new(vec![]), &sid);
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
    let mut opts = options(&dir, &model);
    opts.home = dir.join(".home");
    opts.question_timeout = Some(Duration::from_millis(80));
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
    assert!(drain(&mut ev).iter().any(|e| {
        matches!(e, AgentEvent::QuestionAnswered { response, .. } if response.timed_out)
    }));

    let report2 = eng.run_wakeup_turn(&wake).await.unwrap();
    assert_eq!(report2.final_text, "Okay, proceeding.");
    assert_paired(eng.history());
}

#[tokio::test]
async fn ask_in_code_repl_returns_immediately_and_wait_hears_answer() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::new(vec![
        vec![code(
            r#"const res = await ask([{ header: "Auth", question: "Pick auth", options: ["OAuth", "API key"] }]);
const ev = await wait({ timeout_ms: 2000 });
log(JSON.stringify({ res, ev }));"#,
        )],
        vec![text("Got it.")],
    ]);
    let (mut eng, handle, mut ev) = engine(&dir, &model).await;
    handle.enable_question_ui();

    let h = handle.clone();
    let responder = tokio::spawn(async move {
        while let Some(e) = ev.recv().await {
            if let AgentEvent::QuestionRequested { id, questions } = e {
                // Let JS enter `await wait(...)` before delivering the answer.
                tokio::time::sleep(Duration::from_millis(30)).await;
                h.answer_question(&id, answer("Auth", &questions[0].question, "OAuth"));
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
    let (mut eng, _handle, _ev) = engine(&dir, &model).await;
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

    let (mut eng, _h, _ev) = engine(&dir, &model).await;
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
    let (mut eng, handle, _ev) = engine(&dir, &model).await;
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
    let (mut eng, handle, _ev) = engine(&dir, &model).await;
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

#[tokio::test]
async fn retry_after_stalled_request_delivers_queued_user_steer() {
    use chicken_core::wire::{ModelClient, RequestConfig, TurnOutput, WireEvent};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct StallOnceModel {
        calls: AtomicUsize,
        handle: std::sync::Mutex<Option<chicken_core::engine::EngineHandle>>,
        seen_second: std::sync::Mutex<Vec<String>>,
    }

    #[async_trait::async_trait]
    impl ModelClient for StallOnceModel {
        async fn stream_turn(
            &self,
            _cfg: &RequestConfig,
            history: &[HistoryItem],
            tx: tokio::sync::mpsc::UnboundedSender<WireEvent>,
            _cancel: tokio::sync::watch::Receiver<bool>,
        ) -> anyhow::Result<TurnOutput> {
            let n = self.calls.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                // Simulate a user queuing a steer while the first request stalls before output.
                if let Some(h) = self.handle.lock().unwrap().as_ref() {
                    assert!(h.steer("prioritize the bug fix"));
                }
                anyhow::bail!("WebSocket stalled (no pong after 10s)");
            }
            *self.seen_second.lock().unwrap() = user_texts(history);
            let _ = tx.send(WireEvent::TextDelta {
                item_id: "m1".into(),
                phase: Some("final_answer".into()),
                delta: "Got your steer.".into(),
            });
            let _ = tx.send(WireEvent::TextDone {
                item_id: "m1".into(),
                phase: Some("final_answer".into()),
                full: "Got your steer.".into(),
            });
            Ok(TurnOutput {
                items: vec![HistoryItem::AssistantMessage {
                    id: Some("m1".into()),
                    phase: Some("final_answer".into()),
                    text: "Got your steer.".into(),
                }],
                ..Default::default()
            })
        }

        fn fork(&self) -> Arc<dyn ModelClient> {
            unreachable!()
        }
    }

    let (_d, dir) = tmp();
    let model = Arc::new(StallOnceModel {
        calls: AtomicUsize::new(0),
        handle: std::sync::Mutex::new(None),
        seen_second: std::sync::Mutex::new(Vec::new()),
    });
    let mut opts = EngineOptions::new(dir.clone(), model.clone());
    opts.home = dir.with_file_name("state");
    opts.connect_mcp = false;
    let (mut eng, handle, _ev) = Engine::new(opts).await.unwrap();
    *model.handle.lock().unwrap() = Some(handle);

    let report = eng.run_turn("start work", vec![]).await.unwrap();
    assert_eq!(report.final_text, "Got your steer.");
    assert_eq!(model.calls.load(Ordering::SeqCst), 2);
    let seen = model.seen_second.lock().unwrap().clone();
    assert!(
        seen.iter().any(|t| t.contains("prioritize the bug fix")),
        "queued steer must be injected before retrying: {seen:?}"
    );
}

#[tokio::test]
async fn runs_output_diff_and_snapshots_survive_compaction_and_resume() {
    let (_d, dir) = tmp();
    std::fs::write(dir.join("metric.txt"), "version=1\n").unwrap();

    let model = ScriptedModel::new(vec![
        // Turn 1: direct bash (with ANSI + \r progress), then JS write + JS bash.
        vec![
            call(
                "bash",
                json!({
                    "command": "printf '\\033[32mbuild 50%%\\rbuild 100%%\\033[0m\\nscore 100\\n'"
                }),
            ),
            code(
                r#"
                await write("metric.txt", "version=2\n");
                const r = await bash("echo 'score 80'");
                ({ id: r.id, out: r.stdout.trim() })
                "#,
            ),
        ],
        vec![text("first phase done")],
        // Turn 2 (after compaction): query runs, output (clean + raw), diff, snapshot, and restore.
        vec![code(
            r#"
            const list = await runs();
            const raw1 = await output(1, { raw: true });
            const clean1 = await output(1);
            const outDiff = await diff(1, 2);
            const fileDiff = await diff(1, 2, "metric.txt");
            const snap2 = await snapshot(2, "metric.txt");
            await write("metric.txt", "version=3\n");
            const r3 = await bash("echo 'score 70'");
            ({
                ids: list.map(r => r.id),
                rawHasAnsi: raw1.includes("\x1b["),
                cleanHasAnsi: clean1.includes("\x1b["),
                cleanHas100: clean1.includes("build 100%") && !clean1.includes("build 50%"),
                outDiffHasDelta: outDiff.includes("-score 100") && outDiff.includes("+score 80"),
                snap2: snap2.trim(),
                fileDiffHasV2: fileDiff.includes("+version=2"),
                r3Id: r3.id,
            })
            "#,
        )],
        vec![text("compacted phase done")],
        // Turn 3 (after /resume): monotonic run IDs continue and earlier run #1 is still readable.
        vec![code(
            r#"
            const r4 = await bash("echo resumed");
            const out1 = await output(1, { grep: "score" });
            ({ r4Id: r4.id, out1 })
            "#,
        )],
        vec![text("resumed phase done")],
    ]);

    let (mut eng, _h, _ev) = engine(&dir, &model).await;
    eng.run_turn("run baseline and v2", vec![]).await.unwrap();
    let outs1 = tool_outputs(eng.history());
    assert!(outs1[0].contains("exit 0 · ") && outs1[0].contains(" · #1"), "direct bash header: {}", outs1[0]);
    assert!(outs1[0].contains("build 100%") && !outs1[0].contains("\x1b["), "scrubbed direct bash: {}", outs1[0]);
    assert!(outs1[1].contains("\"id\": 2"), "JS bash id: {}", outs1[1]);

    eng.compact().await.unwrap();
    let compact_facts = user_texts(eng.history()).join("\n");
    assert!(
        compact_facts.contains("Recorded shell runs: #1–#2"),
        "compaction facts missing run range: {compact_facts}"
    );
    assert!(
        compact_facts.contains("JavaScript REPL state from before compaction is still live."),
        "compaction facts missing live JS note: {compact_facts}"
    );

    eng.run_turn("inspect after compaction", vec![]).await.unwrap();
    let outs2 = tool_outputs(eng.history());
    let summary = outs2.last().unwrap();
    assert!(summary.contains("\"rawHasAnsi\": true"), "{summary}");
    assert!(summary.contains("\"cleanHasAnsi\": false"), "{summary}");
    assert!(summary.contains("\"cleanHas100\": true"), "{summary}");
    assert!(summary.contains("\"outDiffHasDelta\": true"), "{summary}");
    assert!(summary.contains("\"snap2\": \"version=2\""), "{summary}");
    assert!(summary.contains("\"fileDiffHasV2\": true"), "{summary}");
    assert!(summary.contains("\"r3Id\": 3"), "{summary}");

    let session = eng.session_id().await;
    drop(eng);

    let (mut resumed, _h2, _ev2) = Engine::new(options_resume(&dir, &model, &session))
        .await
        .unwrap();
    resumed.run_turn("after resume", vec![]).await.unwrap();
    let outs3 = tool_outputs(resumed.history());
    let last = outs3.last().unwrap();
    assert!(last.contains("\"r4Id\": 4"), "run IDs should stay monotonic across resume: {last}");
    assert!(last.contains("score 100"), "run #1 output should survive resume: {last}");
}

#[tokio::test]
async fn incremental_read_returns_unchanged_diff_full_and_resets_on_compaction() {
    let (_d, dir) = tmp();
    let content: String = (1..=60).map(|i| format!("line {i} payload\n")).collect();
    std::fs::write(dir.join("big.rs"), &content).unwrap();

    let model = ScriptedModel::new(vec![
        vec![
            call("read", json!({"path": "big.rs"})),
            call("read", json!({"path": "big.rs"})),
            call("read", json!({"path": "big.rs", "full": true})),
            edit(
                "*** Begin Patch\n*** Update File: big.rs\n line 29 payload\n-line 30 payload\n+line 30 UPDATED\n line 31 payload\n*** End Patch\n",
            ),
            call("read", json!({"path": "big.rs"})),
        ],
        vec![text("first turn done")],
        // After compaction, reading the unchanged file must return full content again.
        vec![call("read", json!({"path": "big.rs"}))],
        vec![text("after compact done")],
    ]);

    let (mut eng, _h, _ev) = engine(&dir, &model).await;
    eng.run_turn("read and edit big.rs", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    assert_eq!(outs.len(), 5);
    assert!(outs[0].contains("   30| line 30 payload"), "first read full: {}", outs[0]);
    assert!(outs[1].contains("unchanged since earlier read"), "second read receipt: {}", outs[1]);
    assert!(outs[1].len() < 200, "unchanged receipt should be tiny: {}", outs[1]);
    assert!(outs[2].contains("   30| line 30 payload"), "full:true overrides cache: {}", outs[2]);
    assert!(
        outs[4].contains("diff since earlier read, +1 -1")
            && outs[4].contains("   30+ line 30 UPDATED")
            && !outs[4].contains("    1| line 1 payload"),
        "post-edit read should be compact numbered diff: {}",
        outs[4]
    );

    eng.compact().await.unwrap();
    eng.run_turn("read again after compaction", vec![]).await.unwrap();
    let after = tool_outputs(eng.history());
    let last = after.last().unwrap();
    assert!(
        last.contains("    1| line 1 payload")
            && last.contains("   30| line 30 UPDATED")
            && !last.contains("unchanged since earlier read"),
        "compaction must clear read cache so model sees full file: {last}"
    );
}

#[tokio::test]
async fn subagents_survive_crash_and_compaction_with_agents_observability_and_close() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::routed(vec![
        // Parent turn 1: spawn two subagents, inspect via agents(), close agent-2.
        ("start work", vec![code(r#"
            await agent("alpha task", { fork: false });
            await agent("beta task", { fork: false });
            const before = await agents();
            const closed = await agents("close", "agent-2");
            const after = await agents();
            ({
                beforeNames: before.map(a => a.name),
                alphaTokens: before.find(a => a.name === "agent-1").tokens,
                closed,
                afterNames: after.map(a => a.name),
            })
        "#)]),
        ("alpha task", vec![call("message", json!({"to": "parent", "text": "alpha ready"}))]),
        ("alpha task", vec![text("alpha idle")]),
        ("beta task", vec![call("message", json!({"to": "parent", "text": "beta ready"}))]),
        ("beta task", vec![text("beta idle")]),
        ("start work", vec![text("turn one complete")]),
        // Parent turn 2 (after compaction): confirm display_history spans compaction.
        ("post compact prompt", vec![text("post compact reply")]),
        // After crash & resume: message restored agent-1 and verify it replies.
        ("post compact prompt", vec![code(r#"
            const list = await agents();
            await message("agent-1", "follow up after crash");
            await wait({ agent: "agent-1", timeout_ms: 5000 });
            ({ restored: list.map(a => a.name) })
        "#)]),
        ("alpha task", vec![call("message", json!({"to": "parent", "text": "alpha survived"}))]),
        ("alpha task", vec![text("done")]),
        ("post compact prompt", vec![text("all restored")]),
    ]);

    let (mut eng, _h, mut ev) = engine(&dir, &model).await;
    eng.run_turn("start work", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    let summary: serde_json::Value = serde_json::from_str(&outs[0]).unwrap();
    assert_eq!(summary["beforeNames"], json!(["agent-1", "agent-2"]), "{summary}");
    assert!(summary["alphaTokens"].as_u64().unwrap_or(0) > 0, "{summary}");
    assert_eq!(summary["closed"]["ok"], json!(true), "{summary}");
    assert_eq!(summary["closed"]["closed"], json!("agent-2"), "{summary}");
    assert_eq!(summary["afterNames"], json!(["agent-1"]), "{summary}");

    // Confirm SubagentClosed event was emitted for agent-2, and capture agent-1's session ID.
    let mut saw_closed = false;
    let mut alpha_session = String::new();
    while let Ok(e) = ev.try_recv() {
        match e {
            AgentEvent::SubagentSpawned { name, session_id, .. } if name == "agent-1" => {
                alpha_session = session_id;
            }
            AgentEvent::SubagentClosed { .. } => saw_closed = true,
            _ => {}
        }
    }
    assert!(saw_closed, "closing via agents() must emit SubagentClosed");
    assert!(!alpha_session.is_empty());

    // Compact the parent, run another turn, then simulate a hard crash on agent-1 (unpaired ToolCall + truncated line).
    eng.compact().await.unwrap();
    eng.run_turn("post compact prompt", vec![]).await.unwrap();
    let parent_session = eng.session_id().await;
    drop((eng, _h, ev));
    // Give the dropped AgentActor task a tick to exit and release its file lock.
    tokio::time::sleep(Duration::from_millis(50)).await;

    let home = dir.with_file_name("state");
    let alpha_events = home.join("sessions").join(&alpha_session).join("events.jsonl");
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().append(true).open(&alpha_events).unwrap();
        writeln!(
            f,
            "{}",
            json!({
                "type": "history",
                "timestamp": "2026-12-29T00:00:00Z",
                "item": {
                    "kind": "tool_call",
                    "id": "fc_crash",
                    "call_id": "call_crash_1",
                    "name": "bash",
                    "is_custom": false,
                    "arguments": "{\"command\":\"sleep 999\"}"
                }
            })
        )
        .unwrap();
        write!(f, "{{\"type\":\"history\",\"truncated_mid_write").unwrap();
    }

    // Resume parent: full compaction display_history + non-closed agent-1 restored & repaired!
    let (mut resumed, _h2, _ev2) = Engine::new(options_resume(&dir, &model, &parent_session))
        .await
        .unwrap();
    let display_users = user_texts(resumed.display_history());
    assert!(
        display_users.iter().any(|t| t == "start work")
            && display_users.iter().any(|t| t == "post compact prompt"),
        "display_history must span compactions: {display_users:?}"
    );
    let display_assistant: Vec<_> = resumed
        .display_history()
        .iter()
        .filter_map(|i| match i {
            HistoryItem::AssistantMessage { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        display_assistant.contains(&"turn one complete")
            && display_assistant.contains(&"post compact reply"),
        "display_history must keep pre- and post-compaction assistant messages: {display_assistant:?}"
    );

    assert_eq!(resumed.restored_subagents().len(), 1, "only non-closed agent-1 should restore");
    assert_eq!(resumed.restored_subagents()[0].name, "agent-1");
    assert_paired(&resumed.restored_subagents()[0].history);

    resumed.run_turn("resume check", vec![]).await.unwrap();
    let all_parent_msgs = user_texts(model.requests().last().unwrap());
    assert!(
        all_parent_msgs
            .iter()
            .any(|t| t.contains("[message from agent-1]: alpha survived")),
        "restored agent-1 must reply after resume: {all_parent_msgs:?}"
    );
}

#[tokio::test]
async fn multi_sibling_nested_subagents_survive_normal_detach_and_double_resume() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::routed(vec![
        // Parent turn 1: spawn two live siblings (agent-1 spawns a nested depth-2 agent-1).
        (
            "launch tree",
            vec![code(r#"
                await agent("sibling one", { fork: false });
                await agent("sibling two", { fork: false });
                "spawned"
            "#)],
        ),
        (
            "sibling one",
            vec![code(r#"
                const r = await agent("grandchild task", { fork: false });
                await message("parent", "s1 got: " + r);
            "#)],
        ),
        ("grandchild task", vec![call("message", json!({"to": "parent", "text": "gc ok"}))]),
        ("grandchild task", vec![text("gc idle")]),
        ("sibling one", vec![text("s1 idle")]),
        ("sibling two", vec![call("message", json!({"to": "parent", "text": "s2 ok"}))]),
        ("sibling two", vec![text("s2 idle")]),
        ("launch tree", vec![text("tree ready")]),
        // After resume #1: send follow-up to agent-1, verify agent-2 also still under main,
        // and verify QuickJS strict option validation / RegExp / "#id" coercion.
        (
            "launch tree",
            vec![code(r#"
                const list = await agents();
                await message("agent-1", "ping after resume 1");
                await wait({ agent: "agent-1", timeout_ms: 5000 });
                let badOptThrew = false;
                try { await output(1, { tail: -5 }); } catch { badOptThrew = true; }
                ({ names: list.map(a => a.name), badOptThrew })
            "#)],
        ),
        ("sibling one", vec![call("message", json!({"to": "parent", "text": "pong 1"}))]),
        ("sibling one", vec![text("s1 idle 2")]),
        ("launch tree", vec![text("resume 1 ok")]),
    ]);

    let (mut eng, h, mut ev) = engine(&dir, &model).await;
    eng.run_turn("launch tree", vec![]).await.unwrap();
    let mut s1_session = String::new();
    while let Ok(e) = ev.try_recv() {
        if let AgentEvent::SubagentSpawned { name, session_id, .. } = e
            && name == "agent-1"
        {
            s1_session = session_id;
        }
    }
    assert!(!s1_session.is_empty());

    // Normal exit uses detach_agents() — must NOT mark live siblings or grandchildren closed!
    let parent_sid = eng.session_id().await;
    h.detach_agents();
    drop((eng, h, ev));
    tokio::time::sleep(Duration::from_millis(60)).await;

    // Also simulate a crash leaving a partial final line without '\n' on agent-1.
    let home = dir.with_file_name("state");
    let s1_events = home.join("sessions").join(&s1_session).join("events.jsonl");
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().append(true).open(&s1_events).unwrap();
        write!(f, "{{\"type\":\"history\",\"partial_without_newline").unwrap();
    }

    // Resume #1: main must have BOTH siblings, and agent-1 must keep its own nested grandchild!
    let (mut eng1, h1, _ev1) = Engine::new(options_resume(&dir, &model, &parent_sid))
        .await
        .unwrap();
    let top_names: Vec<&str> = eng1.restored_subagents().iter().map(|s| s.name.as_str()).collect();
    assert_eq!(top_names, vec!["agent-1", "agent-2"], "siblings must not steal each other");
    assert_eq!(
        eng1.restored_subagents()[0].children.len(),
        1,
        "depth-2 grandchild must remain nested under agent-1"
    );
    assert_eq!(eng1.restored_subagents()[0].children[0].name, "agent-1");

    // Run a turn that appends new events to agent-1 after truncating the partial line on disk.
    eng1.run_turn("after resume 1", vec![]).await.unwrap();
    let outs = tool_outputs(eng1.history());
    let last: serde_json::Value = serde_json::from_str(outs.last().unwrap()).unwrap();
    assert_eq!(last["names"], json!(["agent-1", "agent-2"]), "{last}");
    assert_eq!(last["badOptThrew"], json!(true), "{last}");

    // Detach and resume a SECOND time: proves on-disk repair prevented mid-file corruption!
    h1.detach_agents();
    drop((eng1, h1));
    tokio::time::sleep(Duration::from_millis(60)).await;

    let (eng2, h2, _ev2) = Engine::new(options_resume(&dir, &model, &parent_sid))
        .await
        .unwrap();
    assert_eq!(eng2.restored_subagents().len(), 2, "second resume must still restore both siblings");
    assert_eq!(eng2.restored_subagents()[0].children.len(), 1);
    h2.detach_agents();
}

#[tokio::test]
async fn pass2_read_cache_wire_envelope_regex_compact_dedup_and_utf8_crash_repair() {
    let (_d, dir) = tmp();
    let fpath = dir.join("doc.txt");
    std::fs::write(&fpath, (1..=50).map(|i| format!("line {i}\n")).collect::<String>()).unwrap();

    let model = ScriptedModel::new(vec![
        // Step 1: JS `read("doc.txt", { raw: false })` discarded into a variable must NOT
        // populate the direct-read cache. Also test literal `__CHICKEN_ERR__:` stdout and
        // multiline RegExp `/^pass$/m` in `runs({ grep })`.
        vec![code(r#"
            const discarded = await read("doc.txt", { raw: false });
            const r1 = await bash("printf '__CHICKEN_ERR__:literal\\npass\\n'");
            const out1 = await output(r1.id);
            const matched = await runs({ grep: /^pass$/m });
            ({ len: discarded.length, out1, matchedCount: matched.length })
        "#)],
        // Step 2: Direct `read` tool call MUST still return full contents (never "unchanged").
        vec![call("read", json!({"path": "doc.txt"}))],
        vec![text("Done.")],
        // Post-compaction repeated identical prompt & reply!
        vec![text("Done.")],
    ]);

    let (mut eng, _h, _ev) = engine(&dir, &model).await;
    eng.run_turn("continue", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    let js_res: serde_json::Value = serde_json::from_str(&outs[0]).unwrap();
    assert_eq!(js_res["out1"], json!("__CHICKEN_ERR__:literal\npass\n"), "{js_res}");
    assert_eq!(js_res["matchedCount"], json!(1), "{js_res}");
    assert!(
        outs[1].contains("line 1") && outs[1].contains("line 50") && !outs[1].contains("unchanged"),
        "discarded JS read must not poison direct read cache: {}",
        outs[1]
    );

    eng.compact().await.unwrap();
    eng.run_turn("continue", vec![]).await.unwrap();

    let sid = eng.session_id().await;
    drop(eng);

    // Append a torn trailing line cut halfway through a 2-byte UTF-8 character (`é` = 0xC3 0xA9).
    let home = dir.with_file_name("state");
    let events_path = home.join("sessions").join(&sid).join("events.jsonl");
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().append(true).open(&events_path).unwrap();
        f.write_all(b"{\"type\":\"history\",\"item\":{\"kind\":\"user\",\"text\":\"caf\xc3").unwrap();
    }

    let (resumed, _h2, _ev2) = Engine::new(options_resume(&dir, &model, &sid))
        .await
        .expect("resume must repair mid-UTF-8 torn trailing line");

    let continues = resumed
        .display_history()
        .iter()
        .filter(|i| matches!(i, HistoryItem::User { source: chicken_core::types::UserSource::Human, text, .. } if text == "continue"))
        .count();
    let dones = resumed
        .display_history()
        .iter()
        .filter(|i| matches!(i, HistoryItem::AssistantMessage { text, .. } if text == "Done."))
        .count();
    assert_eq!(continues, 2, "scrollback dedup must preserve repeated 'continue' across compaction");
    assert_eq!(dones, 2, "scrollback dedup must preserve repeated 'Done.' across compaction");
}

#[tokio::test]
async fn closed_subagent_never_runs_zombie_turn_from_buffered_mail() {
    let (_d, dir) = tmp();
    let zombie_marker = dir.join("zombie.txt");
    let model = ScriptedModel::routed(vec![
        (
            "spawn and close",
            vec![code(r#"
                await agent("worker one", { fork: false });
                await message("agent-1", "do zombie work");
                await agents("close", "agent-1");
                "closed"
            "#)],
        ),
        ("worker one", vec![call("message", json!({"to": "parent", "text": "ready"}))]),
        ("worker one", vec![text("idle")]),
        // If a zombie turn ever starts after close, it will write `zombie.txt`.
        (
            "do zombie work",
            vec![call("write", json!({"path": "zombie.txt", "content": "zombie"}))],
        ),
        ("do zombie work", vec![text("ran zombie")]),
        ("spawn and close", vec![text("parent done")]),
    ]);

    let (mut eng, _h, _ev) = engine(&dir, &model).await;
    eng.run_turn("spawn and close", vec![]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        !zombie_marker.exists(),
        "closed subagent must never run a turn from mail buffered before close"
    );
}

#[tokio::test]
async fn pass3_subagent_js_bg_job_survives_close_repl_rewrite_strict_loop_and_fg_final_text() {
    let (_d, dir) = tmp();
    let model = ScriptedModel::routed(vec![
        (
            "pass3 suite",
            vec![code(r#"
                // 1. Subagent starts a JS background bash job and sends progress + final answer.
                const fg = await agent("bg worker", { fork: false });
                await agents("close", "agent-1");
                // Wait for the handed-over JS background job to finish on the main runtime!
                const w = await wait({ timeout_ms: 4000 });
                const allRuns = await runs({ command: "bg_survived" });
                const out = allRuns.length ? await output(allRuns[0].id) : "";

                // 2. REPL rewrite edge cases: n++/c + template literal, obj.of / 2, const{x}, class ASI.
                let n = 10, c = 2;
                const r = n++ / c;
                const tpl = `\nconst inside = 1;\n`;
                const obj = { of: 6 };
                const half = obj.of / 2;
                const{x} = { x: 7 };
                var K =
                  class Foo { val() { return 9; } };
                class Bar { v() { return 3; } }
                const iife = (() => new Bar().v())();

                // 3. Strict loop parsing rejects unknown camelCase field `maxRuns`.
                let badLoopThrew = false;
                try {
                    await loop({ action: "add", interval: "5m", prompt: "x", maxRuns: 2 });
                } catch {
                    badLoopThrew = true;
                }
                ({
                    fg,
                    waitEvent: w.event,
                    running: allRuns[0]?.running,
                    out: out.trim(),
                    tpl,
                    r,
                    half,
                    x,
                    k: new K().val(),
                    iife,
                    badLoopThrew,
                })
            "#)],
        ),
        (
            "bg worker",
            vec![code(r#"
                await bash("sleep 0.2; echo bg_survived", { timeout_ms: 30 });
                await message("parent", "starting bg job");
                "ok"
            "#)],
        ),
        ("bg worker", vec![text("FINAL_FINDINGS")]),
        ("pass3 suite", vec![text("done")]),
    ]);

    let (mut eng, _h, _ev) = engine(&dir, &model).await;
    eng.run_turn("pass3 suite", vec![]).await.unwrap();
    let outs = tool_outputs(eng.history());
    let res: serde_json::Value = serde_json::from_str(&outs[0]).unwrap();
    assert!(
        res["fg"].as_str().unwrap_or("").contains("starting bg job")
            && res["fg"].as_str().unwrap_or("").contains("FINAL_FINDINGS"),
        "foreground subagent must return both sent messages and final_text: {res}"
    );
    assert_eq!(res["running"], json!(false), "handed-over JS bg job must finish after subagent close: {res}");
    assert_eq!(res["out"], json!("bg_survived"), "{res}");
    assert_eq!(res["tpl"], json!("\nconst inside = 1;\n"), "template body must not be rewritten: {res}");
    assert_eq!(res["r"], json!(5), "{res}");
    assert_eq!(res["half"], json!(3), "{res}");
    assert_eq!(res["x"], json!(7), "{res}");
    assert_eq!(res["k"], json!(9), "{res}");
    assert_eq!(res["iife"], json!(3), "{res}");
    assert_eq!(res["badLoopThrew"], json!(true), "{res}");
}

#[tokio::test]
async fn user_shell_command_is_sent_to_model_and_survives_resume() {
    let (_d, dir) = tmp();
    let home = dir.join("home");
    let model = ScriptedModel::new(vec![vec![text("saw it")]]);
    let mut opts = EngineOptions::new(dir.clone(), Arc::new(model.clone()));
    opts.home = home.clone();
    let (mut eng, _h, _ev) = Engine::new(opts).await.unwrap();
    let sid = eng.session_id().await;

    eng.record_user_shell("git status -s", "M foo.rs\n", Some(0), false)
        .await;
    eng.run_turn("what changed?", vec![]).await.unwrap();

    let reqs = model.requests();
    assert_eq!(reqs.len(), 1);
    let sent_shell = reqs[0].iter().any(|item| {
        matches!(item, HistoryItem::User { source: chicken_core::types::UserSource::Context, text, .. }
            if text.contains("git status -s") && text.contains("M foo.rs"))
    });
    assert!(sent_shell, "user shell command & output must reach the model");

    drop(eng);
    let mut resume_opts = EngineOptions::new(dir.clone(), Arc::new(model));
    resume_opts.home = home;
    resume_opts.resume_session = Some(sid);
    let (resumed, _h2, _ev2) = Engine::new(resume_opts).await.unwrap();
    let found = resumed.display_history().iter().find_map(|item| match item {
        HistoryItem::User { text, .. } => chicken_core::engine::parse_user_shell_item(text),
        _ => None,
    });
    assert_eq!(
        found,
        Some(("git status -s".into(), "M foo.rs".into(), Some(0), false))
    );
}

#[tokio::test]
async fn compaction_emits_usage_and_records_telemetry() {
    let (_d, dir) = tmp();
    let home = dir.with_file_name("state");
    let model = ScriptedModel::new(vec![vec![text("first reply")], vec![text("after compact")]]);
    let (mut eng, _h, mut ev) = engine(&dir, &model).await;

    eng.run_turn("hello", vec![]).await.unwrap();
    let _ = drain(&mut ev);

    eng.compact().await.unwrap();
    let events = drain(&mut ev);
    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::CompactionUsage { .. })),
        "compaction should emit CompactionUsage: {events:?}"
    );
    assert!(
        events.iter().any(|e| matches!(e, AgentEvent::Compacted { .. })),
        "compaction should emit Compacted: {events:?}"
    );

    eng.run_turn("continue", vec![]).await.unwrap();
    let new_sid = eng.session_id().await;

    // Telemetry across the compaction chain must include the turn before compaction,
    // the compaction request itself, and the turn after compaction.
    let summary = chicken_core::session::load_session_usage(&home, &new_sid);
    assert_eq!(summary.calls, 3, "expected 2 turns + 1 compaction call: {summary:?}");
    assert!(summary.usage.input_tokens > 0);
}
