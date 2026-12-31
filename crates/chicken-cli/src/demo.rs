//! The offline demo: a scripted model working on a real (tiny) project in a temp directory, so
//! every read, edit, failure and pass on screen actually happens. It is also how the live UI
//! gets looked at while it is being changed, so it covers what a normal session does.
use chicken_core::testing::{Step, call, code, edit, text};
use serde_json::json;
use std::path::PathBuf;

const FILES: [(&str, &str); 6] = [
    ("README.md", "# coop\n\nCounts eggs and packs them, twelve to a carton.\n"),
    (
        "src/eggs.sh",
        "# Cartons needed to hold this many eggs.\ncartons() {\n  echo $(( $1 / 12 ))\n}\n",
    ),
    (
        "src/report.sh",
        ". src/eggs.sh\n\n# One line for the farm gate.\nreport() {\n  echo \"$1 eggs, $(( $1 / 12 )) cartons\"\n}\n",
    ),
    ("src/flock.sh", "# Hens on the roost tonight.\nflock() {\n  echo 9\n}\n"),
    (
        "tests/expect.sh",
        "expect() {\n  sleep 0.4\n  if [ \"$2\" = \"$3\" ]; then echo \"ok    $1\"; return; fi\n  echo \"FAIL  $1\"\n  echo \"error: $1: wanted '$3', got '$2'\" >&2\n  exit 1\n}\n",
    ),
    (
        "tests/run.sh",
        ". tests/expect.sh\n. src/eggs.sh\n. src/report.sh\nexpect 'a full carton' \"$(cartons 12)\" 1\nexpect 'two full cartons' \"$(cartons 24)\" 2\nexpect 'one egg over' \"$(cartons 13)\" 2\nexpect 'an empty nest' \"$(cartons 0)\" 0\nexpect 'the report agrees' \"$(report 13)\" '13 eggs, 2 cartons'\n",
    ),
];

/// Write the project somewhere disposable.
pub fn workspace() -> std::io::Result<tempfile::TempDir> {
    // `/tmp` over macOS's long per-user temp path: it shows in the header.
    let tmp = PathBuf::from("/tmp");
    let dir = tempfile::Builder::new()
        .prefix("chicken-demo-")
        .tempdir_in(if tmp.is_dir() { tmp } else { std::env::temp_dir() })?;
    let root = dir.path().join("coop");
    for (path, body) in FILES {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().expect("files sit under the root"))?;
        std::fs::write(path, body)?;
    }
    Ok(dir)
}

pub fn script() -> Vec<Vec<Step>> {
    use Step::{Reasoning, Sleep};
    let bash = |command: &str| call("bash", json!({ "command": command }));
    let read = |path: &str| call("read", json!({ "path": path }));
    vec![
        vec![
            Sleep(1200),
            text("Let me see how the cartons get counted."),
            read("README.md"),
            bash("ls src tests"),
            bash("grep -rn \"cartons\" src"),
        ],
        vec![
            Sleep(700),
            read("src/eggs.sh"),
            read("src/report.sh"),
            read("tests/run.sh"),
            bash("grep -rn \"CARTON_SIZE\" src"),
        ],
        vec![Sleep(500), bash("sh tests/run.sh")],
        vec![
            Reasoning(String::new()),
            Sleep(900),
            text("Found it: `cartons` rounds down, so a thirteenth egg has nowhere to go."),
            edit(
                "*** Begin Patch\n*** Update File: src/eggs.sh\n@@\n cartons() {\n-  echo $(( $1 / 12 ))\n+  # A part-filled carton is still a carton.\n+  echo $(( ($1 + 11) / 12 ))\n }\n*** End Patch",
            ),
            bash("sh tests/run.sh"),
        ],
        vec![
            Sleep(900),
            text("Closer. The report has its own copy of the same arithmetic, so it still disagrees. I'll have it call `cartons` instead of patching the number twice."),
            read("src/report.sh"),
            edit(
                "*** Begin Patch\n*** Update File: src/report.sh\n@@\n report() {\n-  echo \"$1 eggs, $(( $1 / 12 )) cartons\"\n+  echo \"$1 eggs, $(cartons \"$1\") cartons\"\n }\n*** End Patch",
            ),
            bash("sh tests/run.sh"),
        ],
        vec![
            Sleep(500),
            code("const files = await glob('src/*.sh')\nconst texts = await Promise.all(files.map(f => read(f)))\nfiles.filter((f, i) => texts[i].includes('/ 12'))"),
        ],
        vec![
            Sleep(900),
            text(
                "Thirteen eggs now get two cartons, and all five tests pass.\n\n- **The bug:** `cartons` rounded down, so any part-filled carton vanished.\n- **The other half:** `report` did its own division. It now calls `cartons`, so the two can't drift apart again.\n\n\\[ \\text{cartons} = \\left\\lceil \\frac{\\text{eggs}}{12} \\right\\rceil = \\left\\lfloor \\frac{\\text{eggs} + 11}{12} \\right\\rfloor \\]\n\n| eggs | before | now |\n|---|---|---|\n| 12 | 1 | 1 |\n| 13 | 1 | 2 |\n| 0 | 0 | 0 |\n\nAny $n \\ge 0$ works: for $n = 12k + r$ with $0 < r \\le 12$, that is $k + 1$ cartons. No other file divides by twelve.",
            ),
        ],
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn demo_runs_get_independent_projects() {
        let first = workspace().unwrap();
        let second = workspace().unwrap();
        let path = first.path().join("coop/src/eggs.sh");
        assert!(path.is_file());
        drop(first);
        assert!(!path.exists());
        assert!(second.path().join("coop/src/eggs.sh").is_file());
    }

    #[test]
    fn edits_match_the_seeded_files() {
        for step in script().into_iter().flatten() {
            let Step::Custom { name, input } = step else { continue };
            if name != "edit" {
                continue;
            }
            for line in input.lines().filter(|l| l.starts_with('-')) {
                assert!(FILES.iter().any(|(_, body)| body.contains(&line[1..])), "{line}");
            }
        }
    }
}
