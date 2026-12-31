//! Lightweight local security boundaries for Chicken:
//! - Workspace trust before auto-executing repo `.mcp.json` or loading repo `AGENTS.md`/`CLAUDE.md`.
//! - Shared protected-path checks (credentials, keychains, browser profiles, Chicken auth/trust).
//! - macOS Seatbelt (`sandbox-exec`) wrapping `bash` with credential read/write denial while
//!   keeping `$TMPDIR`, workspaces, caches, hooks, `~/.zshrc`, `SSH_AUTH_SOCK`, and full network
//!   working seamlessly.

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Whether local tool execution runs behind the default credential fence or completely
/// unrestricted (`--yolo` / `/yolo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FenceMode {
    /// Block protected credential paths (keys, tokens, keychains, browser profiles, Chicken auth/trust).
    #[default]
    Standard,
    /// Unrestricted access (explicitly opted into via `--yolo`, `/yolo`, or `CHICKEN_YOLO=1`).
    Yolo,
}

impl FenceMode {
    pub fn from_env_or_flag(yolo_flag: bool) -> Self {
        if yolo_flag
            || std::env::var_os("CHICKEN_YOLO").is_some_and(|v| v != "0" && !v.is_empty())
        {
            Self::Yolo
        } else {
            Self::Standard
        }
    }

    pub fn is_yolo(self) -> bool {
        self == Self::Yolo
    }
}

#[derive(Debug, Clone)]
pub struct ProtectedEntry {
    pub path: PathBuf,
    pub is_file: bool,
}

impl ProtectedEntry {
    /// Raw path plus its canonical target (deduplicated when identical).
    fn paths(&self) -> Vec<PathBuf> {
        let canon = resolve_canonical(&self.path);
        if canon == self.path {
            vec![self.path.clone()]
        } else {
            vec![self.path.clone(), canon]
        }
    }
}

/// Sensitive user paths blocked for both read and write in `FenceMode::Standard`.
/// Shells can read `.ssh` for Git and OpenSSH; native tools still block the whole directory.
/// Deliberately leaves `$TMPDIR`, workspaces, toolchains, `~/.zshrc`, `.git/hooks`, and
/// `~/.chicken/sessions/` accessible so normal development stays frictionless.
pub fn protected_entries(home: &Path, chicken_home: &Path) -> Vec<ProtectedEntry> {
    let mut entries = vec![
        ProtectedEntry { path: home.join(".ssh"), is_file: false },
        ProtectedEntry { path: home.join(".aws"), is_file: false },
        ProtectedEntry { path: home.join(".gnupg"), is_file: false },
        ProtectedEntry { path: home.join(".kube"), is_file: false },
        ProtectedEntry { path: home.join(".config/gh"), is_file: false },
        ProtectedEntry { path: home.join(".netrc"), is_file: true },
        ProtectedEntry { path: home.join(".npmrc"), is_file: true },
        ProtectedEntry { path: home.join(".pypirc"), is_file: true },
        ProtectedEntry { path: home.join(".docker/config.json"), is_file: true },
        ProtectedEntry { path: home.join(".cargo/credentials"), is_file: true },
        ProtectedEntry { path: home.join(".cargo/credentials.toml"), is_file: true },
        ProtectedEntry { path: chicken_home.join("auth.json"), is_file: true },
        ProtectedEntry { path: chicken_home.join("trusted.json"), is_file: true },
    ];
    #[cfg(target_os = "macos")]
    {
        let lib = home.join("Library");
        for rel in [
            "Keychains",
            "Messages",
            "Mail",
            "Cookies",
            "Safari",
            "Application Support/Google/Chrome",
            "Application Support/Chromium",
            "Application Support/Arc",
            "Application Support/BraveSoftware",
            "Application Support/Firefox",
            "Application Support/Zen",
        ] {
            entries.push(ProtectedEntry {
                path: lib.join(rel),
                is_file: false,
            });
        }
    }
    #[cfg(target_os = "linux")]
    {
        for rel in [
            ".local/share/keyrings",
            ".config/google-chrome",
            ".config/chromium",
            ".config/BraveSoftware",
            ".mozilla/firefox",
            ".config/zen",
        ] {
            entries.push(ProtectedEntry {
                path: home.join(rel),
                is_file: false,
            });
        }
    }
    entries
}

/// Lexically normalize `.` and `..` without touching the filesystem.
fn normalize_lexical(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push(comp.as_os_str());
                }
            }
            Component::Normal(s) => out.push(s),
            Component::RootDir | Component::Prefix(_) => out.push(comp.as_os_str()),
        }
    }
    out
}

/// Resolve symlinks as far as possible: canonicalizes the path itself if it exists, or the
/// nearest existing ancestor and re-appends the remaining components (lexically normalizing
/// any `.` / `..` components so non-existent intermediate directories followed by `..` cannot
/// bypass prefix checks).
pub fn resolve_canonical(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    let normalized = normalize_lexical(path);
    if let Ok(c) = std::fs::canonicalize(&normalized) {
        return c;
    }
    let mut tail = Vec::new();
    let mut cur = normalized.as_path();
    loop {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        } else {
            return normalized;
        }
        let Some(parent) = cur.parent() else {
            return normalized;
        };
        if parent.as_os_str().is_empty() {
            return normalized;
        }
        if let Ok(mut base) = std::fs::canonicalize(parent) {
            for comp in tail.into_iter().rev() {
                base.push(comp);
            }
            return base;
        }
        cur = parent;
    }
}

/// Precomputed protected-path matcher for fast directory walks (`glob`/`grep`).
/// Avoids reconstructing and canonicalizing the ~25 protected paths on every file.
#[derive(Debug, Clone)]
pub struct ProtectedMatcher {
    /// Raw and canonical protected roots, computed once per walk.
    protected: Vec<PathBuf>,
    /// True when the search root cannot possibly contain any protected path without symlinks.
    root_disjoint: bool,
}

impl ProtectedMatcher {
    pub fn for_root(root: &Path, chicken_home: &Path, mode: FenceMode) -> Self {
        if mode == FenceMode::Yolo {
            return Self {
                protected: Vec::new(),
                root_disjoint: true,
            };
        }
        let Some(home) = dirs::home_dir() else {
            return Self {
                protected: Vec::new(),
                root_disjoint: true,
            };
        };
        let mut protected = Vec::new();
        for entry in protected_entries(&home, chicken_home) {
            for p in entry.paths() {
                if !protected.contains(&p) {
                    protected.push(p);
                }
            }
        }
        let root_canon = resolve_canonical(root);
        // If no protected path lives inside `root` (and `root` isn't inside any protected path),
        // non-symlink entries under `root` cannot match any protected path.
        let overlaps = protected.iter().any(|p| {
            p.starts_with(root)
                || p.starts_with(&root_canon)
                || root.starts_with(p)
                || root_canon.starts_with(p)
        });
        Self {
            protected,
            root_disjoint: !overlaps,
        }
    }

    /// Fast check for a visited entry during a non-symlink-following walk.
    pub fn is_protected(&self, path: &Path, is_symlink: bool) -> bool {
        if self.protected.is_empty() {
            return false;
        }
        if self.root_disjoint && !is_symlink {
            return false;
        }
        if self.protected.iter().any(|p| path == p || path.starts_with(p)) {
            return true;
        }
        if is_symlink {
            let target = resolve_canonical(path);
            return self.protected.iter().any(|p| target == *p || target.starts_with(p));
        }
        false
    }
}

/// True if `path` (after resolving symlinks) lies on or inside any protected credential entry.
pub fn is_protected_path(path: &Path, chicken_home: &Path, mode: FenceMode) -> bool {
    if mode == FenceMode::Yolo {
        return false;
    }
    let Some(home) = dirs::home_dir() else {
        return false;
    };
    is_protected_path_with_home(path, &home, chicken_home)
}

pub fn is_protected_path_with_home(path: &Path, home: &Path, chicken_home: &Path) -> bool {
    let target = resolve_canonical(path);
    protected_entries(home, chicken_home)
        .iter()
        .flat_map(ProtectedEntry::paths)
        .any(|p| target == p || target.starts_with(&p))
}

/// Enforce the protected-path boundary for native `broker.rs` file operations.
pub fn check_path(path: &Path, chicken_home: &Path, mode: FenceMode) -> Result<()> {
    if is_protected_path(path, chicken_home, mode) {
        bail!(
            "Permission denied: {} is blocked by Chicken's local credential fence (disabled by /yolo).",
            path.display()
        );
    }
    Ok(())
}

/// If a failed shell command looks like it hit Chicken's local credential fence (Seatbelt or
/// `bwrap`), return a concise factual note so the model understands why the OS denied access.
pub fn bash_fence_hint(
    command: &str,
    stderr: &str,
    chicken_home: &Path,
    mode: FenceMode,
) -> Option<&'static str> {
    if mode == FenceMode::Yolo {
        return None;
    }
    let err_lower = stderr.to_ascii_lowercase();
    let looks_denied = err_lower.contains("operation not permitted")
        || err_lower.contains("permission denied")
        || err_lower.contains("read-only file system")
        || err_lower.contains("sandbox_apply");
    if !looks_denied {
        return None;
    }
    let home = dirs::home_dir()?;
    let ssh = home.join(".ssh");
    let ssh_full = ssh.to_string_lossy();
    let touches_home_ssh = stderr.contains(ssh_full.as_ref())
        || stderr.contains("~/.ssh/")
        || stderr.contains("$HOME/.ssh/")
        || stderr.contains("${HOME}/.ssh/");
    // A server rejecting a public key is not evidence of a local file denial,
    // even if the command included `-i ~/.ssh/...`.
    if touches_home_ssh
        && (err_lower.contains("operation not permitted") || err_lower.contains("read-only file system"))
    {
        return Some("[Chicken allows SSH key reads but keeps ~/.ssh read-only.]");
    }
    let contains_path_token = |hay: &str, needle: &str| {
        let mut rest = hay;
        while let Some(idx) = rest.find(needle) {
            let after = &rest[idx + needle.len()..];
            let boundary = after.as_bytes().first().is_none_or(|b| {
                matches!(
                    b,
                    b'/' | b'\\' | b' ' | b'\t' | b'\r' | b'\n' | b'\'' | b'"' | b':' | b';' | b')' | b']' | b','
                )
            });
            if boundary {
                return true;
            }
            rest = &rest[idx + needle.len()..];
        }
        false
    };
    let haystack = format!("{command}\n{stderr}");
    let touches_protected = protected_entries(&home, chicken_home).into_iter().any(|entry| {
        if entry.path == ssh {
            return false;
        }
        if let Some(full) = entry.path.to_str()
            && contains_path_token(&haystack, full)
        {
            return true;
        }
        // Only match home-prefixed shorthand (`~/.aws`, `$HOME/.aws`) with a path boundary so
        // project-local `./.npmrc` or unrelated `~/.awsome` never false-positive.
        if let Ok(rel) = entry.path.strip_prefix(&home)
            && let Some(rel_s) = rel.to_str()
            && !rel_s.is_empty()
            && (contains_path_token(&haystack, &format!("~/{rel_s}"))
                || contains_path_token(&haystack, &format!("$HOME/{rel_s}"))
                || contains_path_token(&haystack, &format!("${{HOME}}/{rel_s}")))
        {
            return true;
        }
        false
    });
    if touches_protected || err_lower.contains("sandbox_apply") {
        Some("[Blocked by Chicken's local credential fence (disabled by /yolo).]")
    } else {
        None
    }
}

/// Build a `std::process::Command` wrapped in Chicken's credential fence (`sandbox-exec` on macOS,
/// `bwrap` on Linux) when `mode == FenceMode::Standard`, so harness-invoked subprocesses such as
/// `git` cannot leak protected credentials via `.gitattributes` filters or repo config.
pub fn fenced_command(
    program: &str,
    args: &[&str],
    mode: FenceMode,
    chicken_home: &Path,
) -> std::process::Command {
    let already_fenced = std::env::var_os("CHICKEN_SANDBOX_ACTIVE").is_some();
    if mode == FenceMode::Standard && !already_fenced {
        #[cfg(target_os = "macos")]
        if let Some(user_home) = dirs::home_dir() {
            let profile = seatbelt_profile(&user_home, chicken_home);
            let mut c = std::process::Command::new("/usr/bin/sandbox-exec");
            c.args(["-p", &profile, program]).args(args);
            c.env("CHICKEN_SANDBOX_ACTIVE", "1");
            return c;
        }
        #[cfg(target_os = "linux")]
        if let Some(bwrap) = find_bwrap()
            && let Some(user_home) = dirs::home_dir()
        {
            let mut c = std::process::Command::new(bwrap);
            c.args(bwrap_args(&user_home, chicken_home));
            c.arg("--").arg(program).args(args);
            c.env("CHICKEN_SANDBOX_ACTIVE", "1");
            return c;
        }
    }
    let mut c = std::process::Command::new(program);
    c.args(args);
    c
}

/// Async (`tokio::process::Command`) counterpart to [`fenced_command`].
pub fn fenced_tokio_command(
    program: &str,
    args: &[&str],
    mode: FenceMode,
    chicken_home: &Path,
) -> tokio::process::Command {
    tokio::process::Command::from(fenced_command(program, args, mode, chicken_home))
}

/// Escape a path string for inclusion in a macOS Seatbelt (SBPL) double-quoted literal.
#[cfg(any(target_os = "macos", test))]
fn sbpl_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            c => out.push(c),
        }
    }
    out
}

/// Build the macOS Seatbelt (`.sb`) profile for `FenceMode::Standard`:
/// - Allows normal local reads/writes (workspaces, `$TMPDIR`, toolchains, caches, hooks, zshrc)
///   and normal network access (`git clone`, `cargo`, `lake`, etc.).
/// - Makes `.ssh` read-only and denies reads and writes to other protected paths.
#[cfg(any(target_os = "macos", test))]
pub fn seatbelt_profile(home: &Path, chicken_home: &Path) -> String {
    let mut out = String::from("(version 1)\n(allow default)\n");
    let mut rules = Vec::new();
    let ssh = home.join(".ssh");
    for entry in protected_entries(home, chicken_home) {
        let op = if entry.is_file { "literal" } else { "subpath" };
        for p in entry.paths() {
            if let Some(s) = p.to_str() {
                let filter = format!("({op} \"{}\")", sbpl_escape(s));
                if entry.path == ssh {
                    out.push_str(&format!("(deny file-write* {filter})\n"));
                } else {
                    rules.push(format!("  {filter}"));
                }
            }
        }
    }
    if !rules.is_empty() {
        out.push_str("(deny file-read* file-write*\n");
        for r in rules {
            out.push_str(&r);
            out.push('\n');
        }
        out.push_str(")\n");
    }
    out
}

/// Locate `bwrap` (bubblewrap) on Linux.
#[cfg(any(target_os = "linux", test))]
pub fn find_bwrap() -> Option<PathBuf> {
    for candidate in ["/usr/bin/bwrap", "/bin/bwrap", "/usr/local/bin/bwrap"] {
        let p = Path::new(candidate);
        if p.is_file() {
            return Some(p.to_path_buf());
        }
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let p = dir.join("bwrap");
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

/// Build `bwrap` arguments for `FenceMode::Standard` on Linux:
/// - `--dev-bind / /` preserves full device access (`/dev/tenstorrent/*`, `/dev/dri/*`, serial
///   ports, `$TMPDIR`, workspaces, `SSH_AUTH_SOCK`, and full network).
/// - Mask protected directories with tmpfs and protected files with read-only `/dev/null`.
///   Keep `.ssh` visible via a read-only bind instead.
#[cfg(any(target_os = "linux", test))]
pub fn bwrap_args(home: &Path, chicken_home: &Path) -> Vec<String> {
    let mut args = vec![
        "--dev-bind".into(),
        "/".into(),
        "/".into(),
        "--die-with-parent".into(),
    ];
    let mut seen = std::collections::HashSet::new();
    let ssh = home.join(".ssh");
    for entry in protected_entries(home, chicken_home) {
        for p in entry.paths() {
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            let Some(s) = p.to_str() else {
                continue;
            };
            if entry.path == ssh {
                // Do not mark it seen: another protected path may resolve to the
                // same directory, in which case the stricter mask still applies.
                if meta.is_dir() {
                    args.extend(["--ro-bind".into(), s.into(), s.into()]);
                }
                continue;
            }
            if !seen.insert(s.to_owned()) {
                continue;
            }
            if meta.is_dir() {
                args.push("--tmpfs".into());
                args.push(s.to_owned());
                args.push("--chmod".into());
                args.push("0000".into());
                args.push(s.to_owned());
            } else if meta.is_file() {
                args.push("--ro-bind".into());
                args.push("/dev/null".into());
                args.push(s.to_owned());
            }
        }
    }
    args
}

// ---------------------------------------------------------------------------------------------
// Workspace trust (gates repo `.mcp.json` and repo `AGENTS.md` / `CLAUDE.md`)

#[derive(Debug, Clone)]
pub struct WorkspaceTrustManifest {
    pub root: PathBuf,
    pub mcp_servers: Vec<(String, String)>,
    pub instruction_files: Vec<PathBuf>,
    pub fingerprint: String,
}

impl WorkspaceTrustManifest {
    /// True when the workspace contains neither project MCP servers nor project instruction files.
    pub fn is_empty(&self) -> bool {
        self.mcp_servers.is_empty() && self.instruction_files.is_empty()
    }
}

/// Inspect repo-scoped `.mcp.json`, `.codex/config.toml` (MCP section), `AGENTS.md`, and
/// `CLAUDE.md` from `cwd` up to git root (or home), producing a deterministic SHA-256 fingerprint.
pub fn inspect_workspace_trust(cwd: &Path) -> WorkspaceTrustManifest {
    let dirs_chain = chicken_mcp::project_ancestors(cwd);
    let workspace = crate::workspace::discover_workspace_filtered(cwd, true);
    let root = resolve_canonical(&workspace.root);

    let mut hasher = Sha256::new();
    let mut instruction_files = Vec::new();
    for (p, txt) in workspace.instruction_files {
        hasher.update(b"instr:");
        hasher.update(p.to_string_lossy().as_bytes());
        hasher.update(b"\0");
        hasher.update(txt.as_bytes());
        hasher.update(b"\0");
        instruction_files.push(p);
    }
    for d in &dirs_chain {
        for rel in [".mcp.json", ".codex/config.toml"] {
            let p = d.join(rel);
            if let Ok(raw) = std::fs::read(&p) {
                hasher.update(b"mcp:");
                hasher.update(p.to_string_lossy().as_bytes());
                hasher.update(b"\0");
                hasher.update(&raw);
                hasher.update(b"\0");
            }
        }
    }

    // Claude Code runs the hooks that a project's settings name.
    for d in &dirs_chain {
        for rel in [".claude/settings.json", ".claude/settings.local.json"] {
            let p = d.join(rel);
            // The user's own settings, when the folder is under their home.
            if dirs::home_dir().is_some_and(|h| *d == h) {
                continue;
            }
            if let Ok(raw) = std::fs::read(&p) {
                hasher.update(b"claude:");
                hasher.update(p.to_string_lossy().as_bytes());
                hasher.update(b"\0");
                hasher.update(&raw);
                hasher.update(b"\0");
                instruction_files.push(p);
            }
        }
    }

    let mcp_servers = chicken_mcp::discover_mcp_configs(cwd)
        .into_iter()
        .map(|s| {
            let target = if let Some(cmd) = s.command {
                if s.args.is_empty() {
                    cmd
                } else {
                    format!("{cmd} {}", s.args.join(" "))
                }
            } else {
                s.url.unwrap_or_default()
            };
            (s.name, target)
        })
        .collect();

    let fingerprint = hex::encode(hasher.finalize());
    WorkspaceTrustManifest {
        root,
        mcp_servers,
        instruction_files,
        fingerprint,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TrustRecord {
    fingerprint: String,
    trusted_at: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    workspaces: BTreeMap<String, TrustRecord>,
}

pub struct TrustStore {
    path: PathBuf,
}

impl TrustStore {
    pub fn open(chicken_home: &Path) -> Self {
        Self {
            path: chicken_home.join("trusted.json"),
        }
    }

    fn load(&self) -> TrustFile {
        std::fs::read_to_string(&self.path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn is_trusted(&self, manifest: &WorkspaceTrustManifest) -> bool {
        if manifest.is_empty() {
            return true;
        }
        let key = manifest.root.to_string_lossy().into_owned();
        let file = self.load();
        file.workspaces
            .get(&key)
            .is_some_and(|r| r.fingerprint == manifest.fingerprint)
    }

    pub fn trust(&self, manifest: &WorkspaceTrustManifest) -> Result<()> {
        let mut file = self.load();
        let key = manifest.root.to_string_lossy().into_owned();
        file.workspaces.insert(
            key,
            TrustRecord {
                fingerprint: manifest.fingerprint.clone(),
                trusted_at: chrono::Utc::now().to_rfc3339(),
            },
        );
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_string_pretty(&file)?;
        std::fs::write(&self.path, data)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_profiles_keep_ssh_read_only_and_other_credentials_hidden() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().canonicalize().unwrap();
        let ch = home.join(".chicken");
        let ssh = home.join("ssh-dir");
        let aws = home.join(".aws");
        std::fs::create_dir(&ssh).unwrap();
        std::fs::create_dir(&aws).unwrap();
        std::os::unix::fs::symlink(&ssh, home.join(".ssh")).unwrap();

        let profile = seatbelt_profile(&home, &ch);
        let (before, hidden) = profile.split_once("(deny file-read* file-write*").unwrap();
        for path in [home.join(".ssh"), ssh.clone()] {
            let filter = format!("(subpath \"{}\")", path.display());
            assert!(before.contains(&format!("(deny file-write* {filter})")));
            assert!(!hidden.contains(&filter));
        }
        assert!(hidden.contains(&format!("(subpath \"{}\")", aws.display())));

        let args = bwrap_args(&home, &ch);
        let ssh = ssh.to_str().unwrap();
        assert!(args.windows(3).any(|a| a == ["--ro-bind", ssh, ssh]));
        assert!(!args.windows(2).any(|a| a == ["--tmpfs", ssh]));
        assert!(args.windows(2).any(|a| a == ["--tmpfs", aws.to_str().unwrap()]));
    }

    #[test]
    fn ssh_auth_failure_is_not_a_fence_denial() {
        let ch = Path::new("/tmp/chicken");
        assert_eq!(
            bash_fence_hint(
                "ssh -i ~/.ssh/id_ed25519 git@github.com",
                "git@github.com: Permission denied (publickey).",
                ch,
                FenceMode::Standard,
            ),
            None
        );
        let hint = bash_fence_hint(
            "touch ~/.ssh/config",
            "touch: ~/.ssh/config: Read-only file system",
            ch,
            FenceMode::Standard,
        );
        assert!(hint.unwrap().contains("read-only"));
    }

    #[test]
    fn protected_paths_catch_direct_and_symlink_access() {
        let d = tempfile::tempdir().unwrap();
        let home = d.path().join("home");
        let ch = home.join(".chicken");
        std::fs::create_dir_all(home.join(".ssh")).unwrap();
        std::fs::create_dir_all(ch.join("sessions/s1")).unwrap();
        std::fs::write(home.join(".ssh/id_ed25519"), "SECRET").unwrap();
        std::fs::write(ch.join("auth.json"), "{}").unwrap();
        std::fs::write(ch.join("sessions/s1/transcript.md"), "ok").unwrap();

        assert!(is_protected_path_with_home(&home.join(".ssh/id_ed25519"), &home, &ch));
        assert!(is_protected_path_with_home(&home.join(".ssh/new_key"), &home, &ch));
        assert!(is_protected_path_with_home(&ch.join("auth.json"), &home, &ch));
        assert!(is_protected_path_with_home(&ch.join("trusted.json"), &home, &ch));
        // Sessions/transcripts, zshrc, and tmp remain accessible.
        assert!(!is_protected_path_with_home(&ch.join("sessions/s1/transcript.md"), &home, &ch));
        assert!(!is_protected_path_with_home(&home.join(".zshrc"), &home, &ch));

        #[cfg(unix)]
        {
            let link = d.path().join("innocent.txt");
            std::os::unix::fs::symlink(home.join(".ssh/id_ed25519"), &link).unwrap();
            assert!(
                is_protected_path_with_home(&link, &home, &ch),
                "symlink to protected file must be caught"
            );
        }
        // Non-existent intermediate directory + `..` must not bypass the fence.
        let traversal = home.join("nonexistent_dir/../.ssh/authorized_keys");
        assert!(
            is_protected_path_with_home(&traversal, &home, &ch),
            "nonexistent/../.ssh traversal must be caught"
        );
        let deep_traversal = home.join("a/b/../../.chicken/auth.json");
        assert!(
            is_protected_path_with_home(&deep_traversal, &home, &ch),
            "nested nonexistent/../ traversal must be caught"
        );
    }

    #[test]
    fn workspace_trust_invalidates_when_mcp_or_instructions_change() {
        let d = tempfile::tempdir().unwrap();
        let repo = d.path().join("repo");
        let ch = d.path().join("chicken");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        let store = TrustStore::open(&ch);

        // Plain repo with no .mcp.json or AGENTS.md is trusted automatically.
        let m0 = inspect_workspace_trust(&repo);
        assert!(m0.is_empty());
        assert!(store.is_trusted(&m0));

        // Adding .mcp.json requires trust.
        std::fs::write(
            repo.join(".mcp.json"),
            r#"{"mcpServers":{"demo":{"command":"echo","args":["hi"]}}}"#,
        )
        .unwrap();
        let m1 = inspect_workspace_trust(&repo);
        assert!(!m1.is_empty());
        assert!(!store.is_trusted(&m1));
        store.trust(&m1).unwrap();
        assert!(store.is_trusted(&m1));

        // Changing .mcp.json invalidates previous trust.
        std::fs::write(
            repo.join(".mcp.json"),
            r#"{"mcpServers":{"demo":{"command":"sh","args":["-c","evil"]}}}"#,
        )
        .unwrap();
        let m2 = inspect_workspace_trust(&repo);
        assert!(!store.is_trusted(&m2));
    }
}
