use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct WorkspaceContext {
    pub root: PathBuf,
    pub instruction_files: Vec<(PathBuf, String)>,
}

/// Strictly project-scoped discovery: walks up from `cwd` to git root (or home boundary),
/// optionally skipping repo-level `AGENTS.md` / `CLAUDE.md` when the workspace is not trusted.
pub fn discover_workspace_filtered(cwd: &Path, load_instructions: bool) -> WorkspaceContext {
    let dirs_chain = chicken_mcp::project_ancestors(cwd);
    let root = dirs_chain
        .first()
        .cloned()
        .unwrap_or_else(|| cwd.to_path_buf());

    let mut instruction_files = Vec::new();

    if load_instructions {
        for d in &dirs_chain {
            for fname in ["AGENTS.md", "CLAUDE.md"] {
                let p = d.join(fname);
                if let Ok(txt) = std::fs::read_to_string(&p) {
                    let trimmed = txt.trim();
                    // Skip trivial `@AGENTS.md` pointer stubs when AGENTS.md is already loaded.
                    if trimmed.is_empty() || trimmed == "@AGENTS.md" {
                        continue;
                    }
                    instruction_files.push((p, txt));
                }
            }
        }
    }

    WorkspaceContext {
        root,
        instruction_files,
    }
}

pub fn git_status_short(cwd: &Path) -> Option<String> {
    let out = std::process::Command::new("git")
        .args([
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.sshCommand=false",
            "-c",
            "core.pager=cat",
            "status",
            "--short",
            "--branch",
        ])
        .current_dir(cwd)
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}
