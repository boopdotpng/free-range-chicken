//! Clickable terminal links (OSC 8 + left-click) that open workspace files in Zed
//! (locally via `zed` / `zed://file/...`, or over SSH via `zed://ssh/<host>/...` and the
//! `chicken ssh` bridge) and web URLs in the default browser.
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenTarget {
    /// Local file path (with optional `:line` or `:line:col`) to open in Zed.
    ZedLocal { arg: String, zed_url: String },
    /// External URL (`https://`, `http://`, `mailto:`, `zed://ssh/...`).
    ExternalUrl(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedLink {
    /// URL emitted in OSC 8 (`\x1b]8;;<osc_url>\x1b\\...`).
    pub osc_url: String,
    /// Target executed on plain left-click inside the TUI.
    pub open_target: OpenTarget,
}

/// Detect the SSH host alias/name when running inside an SSH session, or `None` locally.
pub fn ssh_host() -> Option<&'static str> {
    static HOST: OnceLock<Option<String>> = OnceLock::new();
    HOST.get_or_init(|| {
        let in_ssh = std::env::var_os("SSH_CONNECTION").is_some()
            || std::env::var_os("SSH_TTY").is_some()
            || std::env::var_os("CHICKEN_SSH_HOST").is_some();
        if !in_ssh {
            return None;
        }
        if let Ok(h) = std::env::var("CHICKEN_SSH_HOST") {
            let trimmed = h.trim();
            if !trimmed.is_empty() {
                // Strip optional `user@` prefix if passed to `chicken ssh user@host`.
                let host = trimmed.rsplit_once('@').map_or(trimmed, |(_, h)| h);
                if !host.is_empty() {
                    return Some(host.to_owned());
                }
            }
        }
        let out = Command::new("hostname").arg("-s").output().ok()?;
        let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (!s.is_empty()).then_some(s)
    })
    .as_deref()
}

/// Resolve a Markdown or divider link target into an OSC 8 URL and click target.
pub fn resolve(raw: &str, cwd: &Path, ssh_host: Option<&str>) -> Option<ResolvedLink> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.starts_with("http://")
        || raw.starts_with("https://")
        || raw.starts_with("mailto:")
        || raw.starts_with("zed://")
    {
        return Some(ResolvedLink {
            osc_url: raw.to_owned(),
            open_target: OpenTarget::ExternalUrl(raw.to_owned()),
        });
    }
    // Strip `file://` (with optional localhost authority) and decode percent-escapes.
    let (body, is_file_uri) = if let Some(rest) = raw.strip_prefix("file://") {
        let rest = rest.strip_prefix("localhost").unwrap_or(rest);
        (rest, true)
    } else {
        (raw, false)
    };
    let (path_raw, line, col) = split_location(body);
    let path_decoded = if is_file_uri {
        percent_decode(path_raw)
    } else {
        path_raw.to_owned()
    };
    if path_decoded.is_empty() {
        return None;
    }
    let expanded = if let Some(rest) = path_decoded.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
    {
        home.join(rest)
    } else {
        PathBuf::from(&path_decoded)
    };
    let joined = if expanded.is_absolute() {
        expanded
    } else {
        cwd.join(&expanded)
    };
    let abs = normalize_path(&joined);
    let abs_str = abs.to_string_lossy();
    if !abs_str.starts_with('/') {
        return None;
    }
    let loc = match (line, col) {
        (Some(l), Some(c)) => format!(":{l}:{c}"),
        (Some(l), None) => format!(":{l}"),
        _ => String::new(),
    };
    let encoded = percent_encode_path(&abs_str);
    if let Some(host) = ssh_host {
        let osc_url = format!("zed://ssh/{host}{encoded}{loc}");
        Some(ResolvedLink {
            open_target: OpenTarget::ExternalUrl(osc_url.clone()),
            osc_url,
        })
    } else {
        let zed_url = format!("zed://file{encoded}{loc}");
        Some(ResolvedLink {
            osc_url: zed_url.clone(),
            open_target: OpenTarget::ZedLocal {
                arg: format!("{abs_str}{loc}"),
                zed_url,
            },
        })
    }
}

/// Open a resolved link target without disturbing the terminal (spawns detached).
pub fn open(target: &OpenTarget) -> Result<(), String> {
    match target {
        OpenTarget::ZedLocal { arg, zed_url } => {
            if spawn_detached("zed", &[arg.as_str()]) {
                return Ok(());
            }
            for fallback in [
                "/opt/homebrew/bin/zed",
                "/usr/local/bin/zed",
                "/Applications/Zed.app/Contents/MacOS/cli",
            ] {
                if Path::new(fallback).is_file() && spawn_detached(fallback, &[arg.as_str()]) {
                    return Ok(());
                }
            }
            open_external_url(zed_url)
        }
        OpenTarget::ExternalUrl(url) => open_external_url(url),
    }
}

fn open_external_url(url: &str) -> Result<(), String> {
    // When running over `chicken ssh`, ask the local Mac bridge to open `zed://` / `https://`.
    if crate::bridge::has_bridge() && crate::bridge::open_url(url).is_ok() {
        return Ok(());
    }
    #[cfg(target_os = "macos")]
    {
        if spawn_detached("open", &[url]) {
            return Ok(());
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        if spawn_detached("xdg-open", &[url]) {
            return Ok(());
        }
    }
    Err(format!("could not open {url}"))
}

fn spawn_detached(program: &str, args: &[&str]) -> bool {
    Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

/// Split optional `#L10`, `#L10-L20`, `#L10C5`, `:10`, or `:10:5` suffixes from a path.
fn split_location(input: &str) -> (&str, Option<u32>, Option<u32>) {
    if let Some((path, frag)) = input.split_once('#') {
        let frag = frag.trim();
        if let Some(rest) = frag.strip_prefix('L').or_else(|| frag.strip_prefix('l')) {
            let head = rest.split('-').next().unwrap_or(rest);
            if let Some((l_str, c_str)) = head.split_once('C').or_else(|| head.split_once('c'))
                && let (Ok(l), Ok(c)) = (l_str.parse::<u32>(), c_str.parse::<u32>())
            {
                return (path, Some(l), Some(c));
            }
            if let Ok(l) = head.parse::<u32>() {
                return (path, Some(l), None);
            }
        }
        return (path, None, None);
    }
    if let Some((prefix, last)) = input.rsplit_once(':')
        && !prefix.is_empty()
        && let Ok(n1) = last.parse::<u32>()
    {
        if let Some((p2, mid)) = prefix.rsplit_once(':')
            && !p2.is_empty()
            && let Ok(n0) = mid.parse::<u32>()
        {
            return (p2, Some(n0), Some(n1));
        }
        return (prefix, Some(n1), None);
    }
    (input, None, None)
}

fn normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn percent_encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.bytes() {
        match b {
            b'%' | b' ' | b'#' | b'?' | b';' | b'[' | b']' => {
                out.push_str(&format!("%{b:02X}"));
            }
            _ => out.push(b as char),
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_relative_paths_and_line_numbers_for_local_and_ssh_zed() {
        let cwd = Path::new("/Users/boop/code/lean");
        let local = resolve("grh-lean/grh/GUIDE.md", cwd, None).unwrap();
        assert_eq!(local.osc_url, "zed://file/Users/boop/code/lean/grh-lean/grh/GUIDE.md");
        assert_eq!(
            local.open_target,
            OpenTarget::ZedLocal {
                arg: "/Users/boop/code/lean/grh-lean/grh/GUIDE.md".into(),
                zed_url: "zed://file/Users/boop/code/lean/grh-lean/grh/GUIDE.md".into(),
            }
        );

        let hash_line = resolve("file:///Users/boop/code/lean/Main.lean#L42-L55", cwd, None).unwrap();
        assert_eq!(hash_line.osc_url, "zed://file/Users/boop/code/lean/Main.lean:42");

        let colon_loc = resolve("src/Statements.lean:12:5", cwd, None).unwrap();
        assert_eq!(colon_loc.osc_url, "zed://file/Users/boop/code/lean/src/Statements.lean:12:5");

        let remote = resolve(
            "grh-lean/grh/GUIDE.md",
            Path::new("/home/boop/lean"),
            Some("tens"),
        )
        .unwrap();
        assert_eq!(remote.osc_url, "zed://ssh/tens/home/boop/lean/grh-lean/grh/GUIDE.md");
        assert_eq!(
            remote.open_target,
            OpenTarget::ExternalUrl("zed://ssh/tens/home/boop/lean/grh-lean/grh/GUIDE.md".into())
        );

        let web = resolve("https://lean-lang.org", cwd, Some("tens")).unwrap();
        assert_eq!(web.osc_url, "https://lean-lang.org");
    }
}
