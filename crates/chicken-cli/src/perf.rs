//! Release workloads for scripts/perf.py, run one per test process.
use crate::ui::{highlight, markdown};
use chicken_core::engine::{Engine, EngineOptions};
use chicken_core::testing::{ScriptedModel, call, code, edit, text};
use chicken_core::types::HistoryItem;
use chicken_core::wire::{ModelClient, RequestConfig, TurnOutput, WireEvent};
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};
use tokio::sync::{mpsc, watch};

#[test]
#[ignore]
fn perf_stream_code() {
    highlight::preload_sync();
    let mut md = "```rust\n".to_string();
    let mut samples = Vec::new();
    for n in 0..300 {
        md.push_str(&format!("let item_{n} = values.get({n}).unwrap_or(&0);\n"));
        let t = Instant::now();
        std::hint::black_box(markdown::render(&md, 116));
        samples.push(t.elapsed().as_nanos());
    }
    println!("PERF rust_fence_layout {samples:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn perf_read() {
    tool_turns("read", "1| ok").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn perf_code() {
    tool_turns("code", "42").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn perf_bash() {
    tool_turns("bash", "exit 0").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore]
async fn perf_edit() {
    tool_turns("edit", "+1 -1").await;
}

async fn tool_turns(name: &str, expected: &str) {
    // Reset the history every ten samples: ScriptedModel itself copies every request.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let cwd = root.join("project");
    std::fs::create_dir(&cwd).unwrap();
    for n in 0..10 {
        std::fs::write(cwd.join(format!("{n}.txt")), "ok\n").unwrap();
    }
    let mut samples = Vec::new();
    for batch in 0..20 {
        let model = ScriptedModel::new(vec![]);
        let mut opts = EngineOptions::new(cwd.clone(), Arc::new(model.clone()));
        opts.home = root.join("state");
        opts.connect_mcp = false;
        let (mut engine, _handle, mut events) = Engine::new(opts).await.unwrap();
        for n in 0..10 {
            let step = match name {
                "read" => call("read", json!({"path": format!("{n}.txt")})),
                "code" => code("21 * 2"),
                "bash" => call("bash", json!({"command":"printf ok"})),
                "edit" => {
                    let (old, new) = if batch % 2 == 0 {
                        ("ok", "new")
                    } else {
                        ("new", "ok")
                    };
                    edit(&format!(
                        "*** Begin Patch\n*** Update File: {n}.txt\n-{old}\n+{new}\n*** End Patch"
                    ))
                }
                _ => unreachable!(),
            };
            model.push_response(vec![step]);
            model.push_response(vec![text("done")]);
            let start = Instant::now();
            let turn = engine.run_turn("go", vec![]).await.unwrap();
            samples.push(start.elapsed().as_nanos());
            assert_eq!(turn.final_text, "done");
            let [.., HistoryItem::ToolOutput { output, .. }, _] = engine.history() else {
                panic!("missing tool output");
            };
            assert!(output.contains(expected), "{output}");
            while events.try_recv().is_ok() {}
        }
    }
    println!("PERF turn_{name} {samples:?}");
}

// scripts/perf.py observes the first complete PTY frame containing each marker.
// Only the test model records timestamps; the engine and renderer are unmodified.
struct TimedText;

#[async_trait::async_trait]
impl ModelClient for TimedText {
    async fn stream_turn(
        &self,
        _: &RequestConfig,
        _: &[HistoryItem],
        tx: mpsc::UnboundedSender<WireEvent>,
        _: watch::Receiver<bool>,
    ) -> anyhow::Result<TurnOutput> {
        let mut samples = Vec::new();
        let mut items = Vec::new();
        let phase = Some("final_answer".to_owned());
        let mut sequence = 0;
        for message in 0..10 {
            let item_id = format!("msg_{message}");
            let mut full = String::new();
            let mut emit = |delta: String, marks: &[(&str, &str)]| -> anyhow::Result<()> {
                full.push_str(&delta);
                let event = WireEvent::TextDelta {
                    item_id: item_id.clone(),
                    phase: phase.clone(),
                    delta,
                };
                let ns = SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)?
                    .as_nanos() as u64;
                tx.send(event)?;
                for &(metric, word) in marks {
                    samples.push((metric.to_owned(), word.to_owned(), ns));
                }
                Ok(())
            };
            match message {
                0..=7 => {
                    // Whole words at ~20/s and a faster burst at ~100/s.
                    let burst = message == 7;
                    for n in 0..if burst { 121 } else { 16 } {
                        let word = format!("w{sequence:03}");
                        sequence += 1;
                        let kind = if n == 0 {
                            "first_word"
                        } else if burst {
                            "burst_word"
                        } else {
                            "ready_word"
                        };
                        emit(format!("{word} "), &[(kind, &word)])?;
                        tokio::time::sleep(Duration::from_millis(if burst { 10 } else { 50 }))
                            .await;
                    }
                }
                8 => {
                    // Leading-space tokens: measure from both arrival and the next boundary.
                    for n in 0..=16 {
                        let word = format!("t{n:03}");
                        let prev = format!("t{:03}", n - 1);
                        let mut marks = Vec::new();
                        if n < 16 {
                            marks.push(("split_arrival", word.as_str()));
                        }
                        if n > 0 {
                            marks.push(("split_boundary", prev.as_str()));
                        }
                        emit(
                            if n == 0 {
                                word.clone()
                            } else {
                                format!(" {word}")
                            },
                            &marks,
                        )?;
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
                _ => {
                    emit(
                        "BeforeSpan **unfinished".into(),
                        &[("before_span", "BeforeSpan")],
                    )?;
                    tokio::time::sleep(Duration::from_millis(400)).await;
                    emit(
                        " FinishedSpan** ".into(),
                        &[("closed_span", "FinishedSpan")],
                    )?;
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    emit("\n```text\nCodeLine\n".into(), &[("code_line", "CodeLine")])?;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    emit("```\n".into(), &[])?;
                }
            }
            tx.send(WireEvent::TextDone {
                item_id: item_id.clone(),
                phase: phase.clone(),
                full: full.clone(),
            })?;
            items.push(HistoryItem::AssistantMessage {
                id: Some(item_id),
                phase: phase.clone(),
                text: full,
            });
        }
        std::fs::write(
            chicken_core::auth::chicken_home().join("sent.json"),
            serde_json::to_vec(&samples)?,
        )?;
        Ok(TurnOutput {
            items,
            ..Default::default()
        })
    }

    fn fork(&self) -> Arc<dyn ModelClient> {
        Arc::new(TimedText)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires the PTY driver in scripts/perf.py"]
async fn stream_latency() {
    assert!(
        std::env::var_os("CHICKEN_PERF_PTY").is_some(),
        "use scripts/perf.py --suite stream"
    );
    let mut opts = EngineOptions::new(std::env::current_dir().unwrap(), Arc::new(TimedText));
    opts.connect_mcp = false;
    let chat = crate::app::ChatOptions {
        catalog: vec![opts.model_info.clone()],
        home: opts.home.clone(),
        http: opts.http.clone(),
        demo: true,
        resumed: false,
        verbose: false,
    };
    let (engine, handle, events) = Engine::new(opts).await.unwrap();
    let mut runtime = chicken_core::runtime::AgentRuntime::Codex(Box::new(engine));
    crate::app::chat(
        &mut runtime,
        chicken_core::runtime::RuntimeHandle::Codex(handle),
        events,
        chat,
    )
        .await
        .unwrap();
}
