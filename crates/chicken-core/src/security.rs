//! Lightweight local security boundaries for Chicken:
//! - Workspace trust before auto-executing repo `.mcp.json` or loading repo `AGENTS.md`/`CLAUDE.md`.
//! - Shared protected-path checks (credentials, keychains, browser profiles, Chicken auth/trust).
//! - macOS Seatbelt (`sandbox-exec`) wrapping `bash` with credential read/write denial and
//!   outbound internet blocking (while keeping `$TMPDIR`, localhost, `SSH_AUTH_SOCK`, and local
//!   IPC sockets working).
//! - A tiny loopback HTTP/SOCKS5 proxy inside the trusted process that forwards only localhost,
//!   RFC1918 LAN, and Tailscale (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`) destinations while
//!   rejecting public internet IPs.

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Path, PathBuf};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream, lookup_host};

/// Whether local tool execution runs behind the default fence or completely unrestricted (`--yolo`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FenceMode {
    /// Block protected credential paths and broader internet outbound (allowing localhost,
    /// Unix sockets like `SSH_AUTH_SOCK`, and LAN/Tailscale via the local proxy).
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

/// Sensitive user paths blocked for both read and write in `FenceMode::Standard`.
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
    entries
}

/// Resolve symlinks as far as possible: canonicalizes the path itself if it exists, or the
/// nearest existing ancestor and re-appends the remaining components.
pub fn resolve_canonical(path: &Path) -> PathBuf {
    if let Ok(c) = std::fs::canonicalize(path) {
        return c;
    }
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if let Some(name) = cur.file_name() {
            tail.push(name.to_os_string());
        } else {
            return path.to_path_buf();
        }
        let Some(parent) = cur.parent() else {
            return path.to_path_buf();
        };
        if parent.as_os_str().is_empty() {
            return path.to_path_buf();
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
    for entry in protected_entries(home, chicken_home) {
        let protected_raw = &entry.path;
        let protected_canon = resolve_canonical(protected_raw);
        if target == *protected_raw
            || target.starts_with(protected_raw)
            || target == protected_canon
            || target.starts_with(&protected_canon)
        {
            return true;
        }
    }
    false
}

/// Enforce the protected-path boundary for native `broker.rs` file operations.
pub fn check_path(path: &Path, chicken_home: &Path, mode: FenceMode) -> Result<()> {
    if is_protected_path(path, chicken_home, mode) {
        bail!(
            "Permission denied: {} is a protected credential path (use /yolo or --yolo to allow)",
            path.display()
        );
    }
    Ok(())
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
/// - Allows normal local reads/writes (workspaces, `$TMPDIR`, toolchains, caches, hooks, zshrc).
/// - Denies read & write to sensitive credential paths (keys, tokens, keychains, browsers, Chicken auth/trust).
/// - Denies outbound internet while allowing `localhost:*` and Unix sockets (`SSH_AUTH_SOCK`,
///   local IPC sockets, and the trusted loopback LAN/Tailscale proxy).
#[cfg(any(target_os = "macos", test))]
pub fn seatbelt_profile(home: &Path, chicken_home: &Path) -> String {
    let mut out = String::from(
        "(version 1)\n\
(allow default)\n\
(deny network-outbound)\n\
(allow network-outbound (remote ip \"localhost:*\"))\n\
(allow network-outbound (remote unix-socket))\n",
    );
    let mut rules = Vec::new();
    for entry in protected_entries(home, chicken_home) {
        let mut variants = vec![entry.path.clone()];
        let canon = resolve_canonical(&entry.path);
        if canon != entry.path {
            variants.push(canon);
        }
        let op = if entry.is_file { "literal" } else { "subpath" };
        for p in variants {
            if let Some(s) = p.to_str() {
                rules.push(format!("  ({op} \"{}\")", sbpl_escape(s)));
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

// ---------------------------------------------------------------------------------------------
// Local + LAN + Tailscale loopback proxy (blocks broader internet IPs)

/// True iff `ip` is loopback, RFC1918 private LAN, link-local, or Tailscale (`100.64.0.0/10` /
/// `fd7a:115c:a1e0::/48` / IPv6 ULA `fc00::/7`). Public internet IPs return `false`.
pub fn is_local_or_tailscale(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_local_or_tailscale_v4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_local_or_tailscale_v4(mapped);
            }
            v6.is_loopback()
                || is_ipv6_ula(v6)
                || is_ipv6_link_local(v6)
        }
    }
}

fn is_local_or_tailscale_v4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        // Tailscale CGNAT range: 100.64.0.0/10
        || (o[0] == 100 && (o[1] & 0xc0) == 64)
}

fn is_ipv6_ula(v6: Ipv6Addr) -> bool {
    // fc00::/7 (includes Tailscale fd7a:115c:a1e0::/48)
    (v6.segments()[0] & 0xfe00) == 0xfc00
}

fn is_ipv6_link_local(v6: Ipv6Addr) -> bool {
    // fe80::/10
    (v6.segments()[0] & 0xffc0) == 0xfe80
}

/// Loopback HTTP + SOCKS5 proxy run inside the trusted Chicken process.
/// Sandboxed `bash` processes can talk to localhost, LAN, and Tailscale peers through this
/// proxy while any public internet destination is rejected.
pub struct LocalNetProxy {
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for LocalNetProxy {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl LocalNetProxy {
    pub async fn start() -> Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .context("failed to bind local network proxy")?;
        let addr = listener.local_addr()?;
        let task = tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let _ = handle_proxy_conn(stream).await;
                });
            }
        });
        Ok(Self { addr, task })
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn http_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn socks5_url(&self) -> String {
        format!("socks5h://{}", self.addr)
    }
}

async fn resolve_allowed_target(host: &str, port: u16) -> Result<SocketAddr> {
    let addrs: Vec<SocketAddr> = lookup_host((host, port))
        .await
        .with_context(|| format!("DNS lookup failed for {host}:{port}"))?
        .collect();
    if addrs.is_empty() {
        bail!("no addresses resolved for {host}:{port}");
    }
    for a in &addrs {
        if !is_local_or_tailscale(a.ip()) {
            bail!(
                "blocked outbound internet connection to {host} ({}) — only localhost, LAN, and Tailscale IPs are allowed (use /yolo or --yolo for internet access)",
                a.ip()
            );
        }
    }
    Ok(addrs[0])
}

async fn handle_proxy_conn(client: TcpStream) -> Result<()> {
    let mut peek = [0u8; 1];
    if client.peek(&mut peek).await? == 0 {
        return Ok(());
    }
    if peek[0] == 0x05 {
        handle_socks5(client).await
    } else {
        handle_http_proxy(client).await
    }
}

async fn handle_socks5(mut client: TcpStream) -> Result<()> {
    let mut hdr = [0u8; 2];
    client.read_exact(&mut hdr).await?;
    if hdr[0] != 0x05 {
        bail!("not socks5");
    }
    let nmethods = hdr[1] as usize;
    let mut methods = vec![0u8; nmethods];
    client.read_exact(&mut methods).await?;
    if !methods.contains(&0x00) {
        client.write_all(&[0x05, 0xff]).await?;
        return Ok(());
    }
    client.write_all(&[0x05, 0x00]).await?;

    let mut req = [0u8; 4];
    client.read_exact(&mut req).await?;
    if req[0] != 0x05 || req[1] != 0x01 {
        // Command not supported (only TCP CONNECT).
        client
            .write_all(&[0x05, 0x07, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await?;
        return Ok(());
    }
    let host = match req[3] {
        0x01 => {
            let mut b = [0u8; 4];
            client.read_exact(&mut b).await?;
            Ipv4Addr::from(b).to_string()
        }
        0x03 => {
            let mut len = [0u8; 1];
            client.read_exact(&mut len).await?;
            let mut b = vec![0u8; len[0] as usize];
            client.read_exact(&mut b).await?;
            String::from_utf8(b)?
        }
        0x04 => {
            let mut b = [0u8; 16];
            client.read_exact(&mut b).await?;
            Ipv6Addr::from(b).to_string()
        }
        _ => {
            client
                .write_all(&[0x05, 0x08, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await?;
            return Ok(());
        }
    };
    let mut port_b = [0u8; 2];
    client.read_exact(&mut port_b).await?;
    let port = u16::from_be_bytes(port_b);

    let target = match resolve_allowed_target(&host, port).await {
        Ok(addr) => addr,
        Err(_) => {
            // 0x02 = connection not allowed by ruleset
            client
                .write_all(&[0x05, 0x02, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await?;
            return Ok(());
        }
    };
    let Ok(mut upstream) = TcpStream::connect(target).await else {
        // 0x05 = connection refused
        client
            .write_all(&[0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await?;
        return Ok(());
    };
    client
        .write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
        .await?;
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

async fn handle_http_proxy(client: TcpStream) -> Result<()> {
    let mut reader = BufReader::new(client);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).await? == 0 {
        return Ok(());
    }
    let mut parts = req_line.split_whitespace();
    let Some(method) = parts.next() else {
        return Ok(());
    };
    let Some(target_raw) = parts.next() else {
        return Ok(());
    };
    let version = parts.next().unwrap_or("HTTP/1.1");

    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        headers.push(line);
        if headers.len() > 256 {
            bail!("too many HTTP headers");
        }
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(target_raw, 443)?;
        let mut client = reader.into_inner();
        let target = match resolve_allowed_target(&host, port).await {
            Ok(a) => a,
            Err(e) => {
                let body = format!("{e}\n");
                let resp = format!(
                    "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = client.write_all(resp.as_bytes()).await;
                return Ok(());
            }
        };
        let Ok(mut upstream) = TcpStream::connect(target).await else {
            let _ = client
                .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            return Ok(());
        };
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await?;
        let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        return Ok(());
    }

    // Plain HTTP proxy request: `GET http://host:port/path HTTP/1.1`
    let parsed = url::Url::parse(target_raw).map_err(|e| anyhow!("invalid proxy URL: {e}"))?;
    let host = parsed
        .host_str()
        .ok_or_else(|| anyhow!("missing host in proxy URL"))?
        .trim_matches(|c| c == '[' || c == ']');
    let port = parsed.port_or_known_default().unwrap_or(80);
    let target = match resolve_allowed_target(host, port).await {
        Ok(a) => a,
        Err(e) => {
            let mut client = reader.into_inner();
            let body = format!("{e}\n");
            let resp = format!(
                "HTTP/1.1 403 Forbidden\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = client.write_all(resp.as_bytes()).await;
            return Ok(());
        }
    };
    let Ok(mut upstream) = TcpStream::connect(target).await else {
        let mut client = reader.into_inner();
        let _ = client
            .write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        return Ok(());
    };
    let mut path_q = parsed.path().to_string();
    if path_q.is_empty() {
        path_q.push('/');
    }
    if let Some(q) = parsed.query() {
        path_q.push('?');
        path_q.push_str(q);
    }
    upstream
        .write_all(format!("{method} {path_q} {version}\r\n").as_bytes())
        .await?;
    for h in headers {
        if h.to_ascii_lowercase().starts_with("proxy-connection:") {
            continue;
        }
        upstream.write_all(h.as_bytes()).await?;
    }
    upstream.write_all(b"\r\n").await?;
    let buffered = reader.buffer().to_vec();
    let mut client = reader.into_inner();
    if !buffered.is_empty() {
        upstream.write_all(&buffered).await?;
    }
    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
    Ok(())
}

fn split_host_port(raw: &str, default_port: u16) -> Result<(String, u16)> {
    if let Some(rest) = raw.strip_prefix('[') {
        let (host, after) = rest
            .split_once(']')
            .ok_or_else(|| anyhow!("invalid IPv6 host: {raw}"))?;
        let port = match after.strip_prefix(':') {
            Some(p) => p.parse::<u16>()?,
            None => default_port,
        };
        return Ok((host.to_string(), port));
    }
    if let Some((host, p)) = raw.rsplit_once(':') {
        Ok((host.to_string(), p.parse::<u16>()?))
    } else {
        Ok((raw.to_string(), default_port))
    }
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
    let home = dirs::home_dir();
    let mut dirs_chain = Vec::new();
    let mut cur = Some(cwd.to_path_buf());
    while let Some(d) = cur {
        let is_git = d.join(".git").exists();
        dirs_chain.push(d.clone());
        if is_git || home.as_deref() == Some(d.as_path()) {
            break;
        }
        cur = d.parent().map(|p| p.to_path_buf());
    }
    let root = dirs_chain
        .last()
        .cloned()
        .unwrap_or_else(|| cwd.to_path_buf());
    let root = resolve_canonical(&root);
    dirs_chain.reverse();

    let mut hasher = Sha256::new();
    let mut instruction_files = Vec::new();

    for d in &dirs_chain {
        for fname in ["AGENTS.md", "CLAUDE.md"] {
            let p = d.join(fname);
            if let Ok(txt) = std::fs::read_to_string(&p) {
                let trimmed = txt.trim();
                if trimmed.is_empty() || trimmed == "@AGENTS.md" {
                    continue;
                }
                hasher.update(b"instr:");
                hasher.update(p.to_string_lossy().as_bytes());
                hasher.update(b"\0");
                hasher.update(txt.as_bytes());
                hasher.update(b"\0");
                instruction_files.push(p);
            }
        }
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
    fn classifies_local_tailscale_and_public_ips() {
        assert!(is_local_or_tailscale("127.0.0.1".parse().unwrap()));
        assert!(is_local_or_tailscale("10.0.0.5".parse().unwrap()));
        assert!(is_local_or_tailscale("172.16.4.2".parse().unwrap()));
        assert!(is_local_or_tailscale("192.168.1.50".parse().unwrap()));
        assert!(is_local_or_tailscale("100.64.0.1".parse().unwrap()));
        assert!(is_local_or_tailscale("100.127.255.254".parse().unwrap()));
        assert!(is_local_or_tailscale("::1".parse().unwrap()));
        assert!(is_local_or_tailscale("fd7a:115c:a1e0::2737:e958".parse().unwrap()));
        assert!(is_local_or_tailscale("::ffff:100.64.233.88".parse().unwrap()));

        // Public internet must be rejected.
        assert!(!is_local_or_tailscale("1.1.1.1".parse().unwrap()));
        assert!(!is_local_or_tailscale("8.8.8.8".parse().unwrap()));
        assert!(!is_local_or_tailscale("100.63.255.255".parse().unwrap()));
        assert!(!is_local_or_tailscale("100.128.0.1".parse().unwrap()));
        assert!(!is_local_or_tailscale("140.82.121.4".parse().unwrap()));
        assert!(!is_local_or_tailscale("2606:4700:4700::1111".parse().unwrap()));
        assert!(!is_local_or_tailscale("::ffff:1.1.1.1".parse().unwrap()));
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

    #[tokio::test]
    async fn local_net_proxy_allows_loopback_and_blocks_public_ips() {
        // Start a tiny local HTTP server on loopback.
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let echo_addr = echo_listener.local_addr().unwrap();
        tokio::spawn(async move {
            if let Ok((mut s, _)) = echo_listener.accept().await {
                let mut buf = [0u8; 512];
                let _ = s.read(&mut buf).await;
                let _ = s
                    .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nhello")
                    .await;
            }
        });

        let proxy = LocalNetProxy::start().await.unwrap();

        // 1. Plain HTTP to loopback succeeds through proxy.
        let mut s = TcpStream::connect(proxy.addr()).await.unwrap();
        s.write_all(
            format!("GET http://{echo_addr}/hi HTTP/1.1\r\nHost: {echo_addr}\r\nConnection: close\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.contains("200 OK") && resp.ends_with("hello"), "{resp}");

        // 2. CONNECT to public IP (1.1.1.1:443) is rejected with 403 Forbidden.
        let mut s2 = TcpStream::connect(proxy.addr()).await.unwrap();
        s2.write_all(b"CONNECT 1.1.1.1:443 HTTP/1.1\r\nHost: 1.1.1.1:443\r\n\r\n")
            .await
            .unwrap();
        let mut resp2 = String::new();
        s2.read_to_string(&mut resp2).await.unwrap();
        assert!(resp2.starts_with("HTTP/1.1 403 Forbidden"), "{resp2}");

        // 3. SOCKS5 CONNECT to public IP (1.1.1.1:443) is rejected with reply code 0x02.
        let mut s3 = TcpStream::connect(proxy.addr()).await.unwrap();
        s3.write_all(&[0x05, 0x01, 0x00]).await.unwrap();
        let mut greeting = [0u8; 2];
        s3.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [0x05, 0x00]);
        s3.write_all(&[0x05, 0x01, 0x00, 0x01, 1, 1, 1, 1, 0x01, 0xbb])
            .await
            .unwrap();
        let mut reply = [0u8; 10];
        s3.read_exact(&mut reply).await.unwrap();
        assert_eq!(reply[1], 0x02, "expected ruleset denial 0x02, got {reply:?}");
    }
}
