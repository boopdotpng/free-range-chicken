//! One-shot (piped) mode keeps the same lifecycle as the fullscreen client: it waits for a
//! background subagent's report and lets the model answer it before exiting.
use std::process::{Command, Stdio};

#[test]
fn one_shot_waits_for_background_subagents() {
    let root = concat!(env!("CARGO_MANIFEST_DIR"), "/../..");
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_chicken"))
        .arg("--demo")
        .current_dir(root)
        .env("CHICKEN_HOME", home.path())
        .env("CHICKEN_DEMO_AGENTS", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("Waiting on agent-1."), "{stdout}");
    // The report woke the model before chicken exited.
    assert!(stdout.contains("agent-1 reported the crate layout."), "{stdout}");
}
