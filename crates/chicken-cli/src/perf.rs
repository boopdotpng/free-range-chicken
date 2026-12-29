//! Release workloads for scripts/perf.py, run one per test process.
use crate::ui::{highlight, markdown};
use chicken_core::engine::{Engine, EngineOptions};
use chicken_core::testing::{ScriptedModel, call, code, text};
use chicken_core::types::HistoryItem;
use serde_json::json;
use std::sync::Arc;
use std::time::Instant;

#[test]
#[ignore]
fn perf_stream_code() {
    highlight::load_assets();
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
async fn perf_tools() {
    // Reset the history every ten samples: ScriptedModel itself copies every request.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let cwd = root.join("project");
    std::fs::create_dir(&cwd).unwrap();
    for n in 0..10 {
        std::fs::write(cwd.join(format!("{n}.txt")), "ok\n").unwrap();
    }
    for name in ["read", "code", "bash"] {
        let mut samples = Vec::new();
        for _ in 0..20 {
            let model = ScriptedModel::new(vec![]);
            let mut opts = EngineOptions::new(cwd.clone(), Arc::new(model.clone()));
            opts.home = root.join("state");
            opts.connect_mcp = false;
            let (mut engine, _handle, mut events) = Engine::new(opts).await.unwrap();
            for n in 0..10 {
                let step = match name {
                    "read" => call("read", json!({"path": format!("{n}.txt")})),
                    "code" => code("21 * 2"),
                    _ => call("bash", json!({"command":"printf ok"})),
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
                assert!(output.contains(if name == "code" { "42" } else { "ok" }), "{output}");
                while events.try_recv().is_ok() {}
            }
        }
        println!("PERF turn_{name} {samples:?}");
    }
}
