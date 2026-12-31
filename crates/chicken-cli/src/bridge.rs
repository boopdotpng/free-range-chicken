//! Unified SSH bridge between your local machine (Mac) and a remote `chicken` session (`tens`):
//!
//! Run `chicken ssh tens` instead of `ssh tens`:
//! - Opens a per-session Unix socket inside your terminal's process tree (inheriting macOS
//!   Microphone TCC permission and clipboard access — zero background daemon needed).
//! - Forwards it over SSH (`-R <remote_sock>:<local_sock>`) and updates a stable per-user
//!   symlink (`/tmp/chicken-bridge-$USER.sock`) so even reattached `tmux` panes find the live
//!   bridge automatically.
//! - Serves two narrowly-scoped local operations (never arbitrary file access):
//!   1. `MIC\0`: live 24 kHz mono i16 PCM stream from the local microphone while recording
//!      (`Ctrl+R` / `/voice`), closing the mic the instant recording stops.
//!   2. `CLIP`: reads the local clipboard image (screenshot or copied image file) and sends its
//!      bytes over SSH when pasting an image (`Ctrl+V`) in the remote TUI.

use crate::{audio, images};
use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Duration;

pub const OP_MIC: &[u8; 4] = b"MIC\0";
pub const OP_MIC_LEGACY: &[u8; 4] = b"CHKN";
pub const OP_CLIP: &[u8; 4] = b"CLIP";
pub const OP_THEME: &[u8; 4] = b"THME";
pub const OP_OPEN: &[u8; 4] = b"OPEN";

/// Cap clipboard image transfers at 32 MiB.
const MAX_CLIP_BYTES: usize = 32 * 1024 * 1024;

/// A connected client or server stream: Unix domain socket (default for `chicken ssh`) or TCP
/// (for `chicken mic-serve` / `CHICKEN_MIC_ADDR`).
pub enum BridgeStream {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

// Both socket types expose the same I/O operations, but no shared socket trait.
macro_rules! forward {
    ($stream:expr, $method:ident($($arg:expr),*)) => {
        match $stream {
            #[cfg(unix)]
            BridgeStream::Unix(s) => s.$method($($arg),*),
            BridgeStream::Tcp(s) => s.$method($($arg),*),
        }
    };
}

impl BridgeStream {
    pub fn connect(endpoint: &str) -> Result<Self> {
        #[cfg(unix)]
        if endpoint.starts_with('/') || endpoint.starts_with('.') {
            let s = UnixStream::connect(endpoint)
                .with_context(|| format!("connecting to chicken bridge at {endpoint}"))?;
            return Ok(Self::Unix(s));
        }
        let s = TcpStream::connect(endpoint)
            .with_context(|| format!("connecting to chicken bridge at {endpoint}"))?;
        Ok(Self::Tcp(s))
    }

    pub fn read_array<const N: usize>(&mut self) -> std::io::Result<[u8; N]> {
        let mut bytes = [0; N];
        self.read_exact(&mut bytes)?;
        Ok(bytes)
    }

    pub fn read_error(&mut self, fallback: &str) -> String {
        let mut msg = String::new();
        let _ = self.read_to_string(&mut msg);
        let msg = msg.trim();
        if msg.is_empty() { fallback } else { msg }.to_owned()
    }

    pub fn send_error(&mut self, msg: &str) {
        let _ = self.write_all(&[1]);
        let _ = self.write_all(msg.as_bytes());
        let _ = self.flush();
    }

    pub fn try_clone(&self) -> std::io::Result<Self> {
        match self {
            #[cfg(unix)]
            Self::Unix(s) => s.try_clone().map(Self::Unix),
            Self::Tcp(s) => s.try_clone().map(Self::Tcp),
        }
    }

    pub fn set_read_timeout(&self, dur: Option<Duration>) -> std::io::Result<()> {
        forward!(self, set_read_timeout(dur))
    }

    #[cfg(any(target_os = "macos", feature = "local-mic"))]
    pub fn set_nonblocking(&self, nb: bool) -> std::io::Result<()> {
        forward!(self, set_nonblocking(nb))
    }

    pub fn shutdown(&self, how: Shutdown) -> std::io::Result<()> {
        forward!(self, shutdown(how))
    }
}

impl Read for BridgeStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        forward!(self, read(buf))
    }
}

impl Write for BridgeStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        forward!(self, write(buf))
    }

    fn flush(&mut self) -> std::io::Result<()> {
        forward!(self, flush())
    }
}

/// Discover an active SSH bridge endpoint on the remote side:
/// 1. `CHICKEN_BRIDGE` env (set by `chicken ssh`), if it's a TCP address or an existing socket.
/// 2. `CHICKEN_MIC_ADDR` env (manual TCP forwarding).
/// 3. `/tmp/chicken-bridge-$USER.sock` symlink (keeps working inside reattached `tmux` sessions).
/// 4. `127.0.0.1:4719` fallback when `SSH_CONNECTION` is set.
pub fn discover_endpoint() -> Option<String> {
    if let Ok(ep) = std::env::var("CHICKEN_BRIDGE") {
        let ep = ep.trim();
        if !ep.is_empty() && (!ep.starts_with('/') || Path::new(ep).exists()) {
            return Some(ep.to_owned());
        }
    }
    if let Ok(ep) = std::env::var("CHICKEN_MIC_ADDR") {
        let ep = ep.trim();
        if !ep.is_empty() {
            return Some(ep.to_owned());
        }
    }
    #[cfg(unix)]
    if let Some(user) = current_user() {
        let link = format!("/tmp/chicken-bridge-{user}.sock");
        if Path::new(&link).exists() {
            return Some(link);
        }
    }
    if std::env::var_os("SSH_CONNECTION").is_some() {
        return Some(audio::DEFAULT_MIC_ADDR.to_owned());
    }
    None
}

/// True when a live bridge socket/address is configured (used to decide whether clipboard image
/// paste should query the local Mac over SSH rather than local `wl-paste`/`xclip`).
pub fn has_bridge() -> bool {
    if std::env::var("CHICKEN_BRIDGE")
        .ok()
        .is_some_and(|v| !v.trim().is_empty())
    {
        return true;
    }
    #[cfg(unix)]
    if let Some(user) = current_user()
        && Path::new(&format!("/tmp/chicken-bridge-{user}.sock")).exists()
    {
        return true;
    }
    false
}

#[cfg(unix)]
fn current_user() -> Option<String> {
    std::env::var("USER")
        .ok()
        .filter(|u| !u.is_empty() && u.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')))
}

/// Request the local Mac's clipboard image over the active SSH bridge and save it near `dest`.
pub fn fetch_clipboard_image(dest: &Path) -> Result<PathBuf> {
    let endpoint = discover_endpoint().ok_or_else(|| {
        anyhow!("no SSH bridge found — connect with `chicken ssh <host>` to paste Mac screenshots")
    })?;
    fetch_clipboard_image_from(&endpoint, dest)
}

pub fn fetch_clipboard_image_from(endpoint: &str, dest: &Path) -> Result<PathBuf> {
    let mut stream = BridgeStream::connect(endpoint)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    stream.write_all(OP_CLIP)?;
    stream.flush()?;
    if stream.read_array()? != [0] {
        bail!("{}", stream.read_error("no image in the clipboard"));
    }
    let [ext_len] = stream.read_array()?;
    let mut ext_bytes = vec![0u8; ext_len as usize];
    stream.read_exact(&mut ext_bytes)?;
    let ext = String::from_utf8(ext_bytes)
        .ok()
        .filter(|e| !e.is_empty() && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| "png".into());

    let len = u32::from_be_bytes(stream.read_array()?) as usize;
    if len == 0 || len > MAX_CLIP_BYTES {
        bail!("invalid clipboard image size ({len} bytes)");
    }
    let mut data = vec![0u8; len];
    stream.read_exact(&mut data)?;

    let out_path = dest.with_extension(&ext);
    if let Some(parent) = out_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_path, &data)?;
    Ok(out_path)
}

/// Ask the local Mac over the active SSH bridge whether macOS is currently in light mode.
#[cfg(not(target_os = "macos"))]
pub fn query_remote_light_mode() -> Option<bool> {
    let endpoint = discover_endpoint()?;
    query_remote_light_mode_from(&endpoint)
}

#[cfg(any(not(target_os = "macos"), test))]
pub fn query_remote_light_mode_from(endpoint: &str) -> Option<bool> {
    let mut stream = BridgeStream::connect(endpoint).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(300)));
    stream.write_all(OP_THEME).ok()?;
    stream.flush().ok()?;
    let [reply] = stream.read_array().ok()?;
    match reply {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Handle one incoming bridge connection (mic streaming, clipboard image, or theme query).
pub fn handle_connection(mut stream: BridgeStream) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let Ok(op) = stream.read_array() else { return };
    match &op {
        OP_MIC | OP_MIC_LEGACY => audio::serve_mic_stream(stream),
        OP_CLIP => serve_clipboard_stream(stream),
        OP_THEME => serve_theme_stream(stream),
        OP_OPEN => serve_open_stream(stream),
        _ => {}
    }
}

/// Strictly allow only `zed://`, `https://`, and `http://` URLs over the bridge.
fn is_safe_bridge_url(url: &str) -> bool {
    !url.is_empty()
        && url.len() <= 4096
        && !url.chars().any(char::is_control)
        && (url.starts_with("zed://") || url.starts_with("https://") || url.starts_with("http://"))
}

fn serve_open_stream(mut stream: BridgeStream) {
    let Ok(len_bytes) = stream.read_array::<4>() else {
        return;
    };
    let len = u32::from_be_bytes(len_bytes) as usize;
    if len == 0 || len > 4096 {
        stream.send_error("invalid url length");
        return;
    }
    let mut buf = vec![0u8; len];
    if stream.read_exact(&mut buf).is_err() {
        return;
    }
    let Ok(url) = std::str::from_utf8(&buf) else {
        stream.send_error("invalid utf-8 url");
        return;
    };
    if !is_safe_bridge_url(url) {
        stream.send_error("disallowed url scheme");
        return;
    }
    #[cfg(target_os = "macos")]
    let ok = Command::new("open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok();
    #[cfg(not(target_os = "macos"))]
    let ok = Command::new("xdg-open")
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .is_ok();
    if ok {
        let _ = stream.write_all(&[0u8]);
        let _ = stream.flush();
    } else {
        stream.send_error("open failed");
    }
}

/// Ask the local host behind `chicken ssh` to open a `zed://` or `https://` URL.
pub fn open_url(url: &str) -> Result<()> {
    if !is_safe_bridge_url(url) {
        bail!("disallowed url");
    }
    let ep = discover_endpoint().ok_or_else(|| anyhow!("no chicken bridge configured"))?;
    let mut stream = BridgeStream::connect(&ep)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
    let bytes = url.as_bytes();
    stream.write_all(OP_OPEN)?;
    stream.write_all(&(bytes.len() as u32).to_be_bytes())?;
    stream.write_all(bytes)?;
    stream.flush()?;
    let status = stream.read_array::<1>()?;
    if status[0] == 0 {
        Ok(())
    } else {
        bail!("{}", stream.read_error("bridge open failed"))
    }
}

fn serve_theme_stream(mut stream: BridgeStream) {
    let byte = match crate::term::os_light_mode() {
        Some(true) => 1u8,
        Some(false) => 0u8,
        None => 2u8,
    };
    let _ = stream.write_all(&[byte]);
    let _ = stream.flush();
}

fn serve_clipboard_stream(mut stream: BridgeStream) {
    let read_image = || -> Result<_> {
        // Use a temp dir so JPEG pastes (which rewrite `.png` -> `.jpg`) are cleaned up on drop.
        let dir = tempfile::Builder::new().prefix("chicken-clip-").tempdir()?;
        let dest = dir.path().join("clip.png");
        let img_path = images::read_local_clipboard_image(&dest)?;
        let ext = img_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("png")
            .to_ascii_lowercase();
        let data = std::fs::read(&img_path)?;
        if data.is_empty() || data.len() > MAX_CLIP_BYTES {
            bail!("clipboard image too large or empty");
        }
        Ok((ext, data))
    };
    match read_image() {
        Ok((ext, data)) => {
            let ext_b = ext.as_bytes();
            let ext_len = ext_b.len().min(16) as u8;
            let _ = stream.write_all(&[0u8, ext_len]);
            let _ = stream.write_all(&ext_b[..ext_len as usize]);
            let _ = stream.write_all(&(data.len() as u32).to_be_bytes());
            let _ = stream.write_all(&data);
            let _ = stream.flush();
        }
        Err(e) => stream.send_error(&e.to_string()),
    }
}

/// `chicken ssh <ssh-args...>`: start a local Unix-socket bridge inside this terminal process
/// (so macOS Microphone permission and clipboard work seamlessly), forward it over SSH, and
/// clean up both sockets on exit.
#[cfg(unix)]
pub fn run_ssh(args: &[String]) -> Result<ExitCode> {
    use std::io::IsTerminal;
    use std::os::unix::fs::PermissionsExt;

    if args.is_empty() {
        bail!("usage: chicken ssh [ssh options] <host> [command...]");
    }

    let id = format!(
        "{}-{}",
        std::process::id(),
        uuid_short()
    );
    let local_sock = std::env::temp_dir().join(format!("chicken-bridge-{id}.sock"));
    let remote_sock = format!("/tmp/chicken-bridge-{id}.sock");
    let _ = std::fs::remove_file(&local_sock);

    let listener = UnixListener::bind(&local_sock)
        .with_context(|| format!("binding local bridge socket {}", local_sock.display()))?;
    let _ = std::fs::set_permissions(&local_sock, std::fs::Permissions::from_mode(0o600));

    let sock_guard = SocketGuard(local_sock.clone());
    std::thread::Builder::new()
        .name("chicken-ssh-bridge".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let Ok(stream) = conn else { break };
                std::thread::spawn(move || handle_connection(BridgeStream::Unix(stream)));
            }
        })?;

    let (ssh_prefix, dest, remote_cmd) = split_ssh_args(args);
    let Some(dest) = dest else {
        // Pure ssh info invocation like `chicken ssh -V`: pass through directly.
        let status = Command::new("ssh").args(args).status()?;
        drop(sock_guard);
        return Ok(exit_code_from_status(status));
    };

    let has_tty_flag = ssh_prefix
        .iter()
        .any(|a| matches!(a.as_str(), "-t" | "-tt" | "-T" | "-N"));
    let mut cmd = Command::new("ssh");
    if !has_tty_flag && std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        cmd.arg("-t");
    }
    cmd.args(["-o", "StreamLocalBindUnlink=yes"]);
    cmd.arg("-R")
        .arg(format!("{remote_sock}:{}", local_sock.display()));
    cmd.args(&ssh_prefix);
    cmd.arg(&dest);

    let gfx_export = match images::Graphics::detect() {
        images::Graphics::Kitty => "export CHICKEN_SSH_GRAPHICS='kitty'\n",
        images::Graphics::Iterm => "export CHICKEN_SSH_GRAPHICS='iterm'\n",
        images::Graphics::Halfblocks => "",
    };
    let safe_host = dest.replace('\'', "'\\''");
    let host_export = format!("export CHICKEN_SSH_HOST='{safe_host}'\n");

    // Update a stable per-user symlink on the remote host so even reattached `tmux` panes can
    // discover the newest live bridge socket without refreshing their environment.
    let user_cmd = if remote_cmd.is_empty() {
        r#""${SHELL:-/bin/bash}" -l"#.to_owned()
    } else {
        remote_cmd.join(" ")
    };
    cmd.arg(format!(
        "export CHICKEN_BRIDGE='{remote_sock}'\n\
{gfx_export}\
{host_export}\
ln -sfn '{remote_sock}' \"/tmp/chicken-bridge-$USER.sock\" 2>/dev/null || true\n\
{user_cmd}\n\
_rc=$?; rm -f '{remote_sock}'; exit $_rc"
    ));

    let status = cmd.status().context("failed to execute ssh")?;
    drop(sock_guard);
    Ok(exit_code_from_status(status))
}

#[cfg(not(unix))]
pub fn run_ssh(_args: &[String]) -> Result<ExitCode> {
    bail!("chicken ssh requires Unix domain sockets")
}

struct SocketGuard(PathBuf);
impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

fn uuid_short() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{:x}", (nanos as u64) ^ ((std::process::id() as u64) << 16))
}

fn exit_code_from_status(status: std::process::ExitStatus) -> ExitCode {
    match status.code() {
        Some(c) => ExitCode::from((c & 0xff) as u8),
        None => ExitCode::from(130),
    }
}

/// Split `ssh [flags] <destination> [remote command...]` following OpenSSH option arity so
/// leading flags stay before `<destination>` and any trailing command runs with `CHICKEN_BRIDGE`.
fn split_ssh_args(args: &[String]) -> (Vec<String>, Option<String>, Vec<String>) {
    // OpenSSH options that take a separate value argument when given standalone.
    const TAKES_ARG: &str = "BbcDEeFIiJLlmOoPpQRSWw";
    let mut prefix = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            i += 1;
            break;
        }
        if let Some(rest) = a.strip_prefix('-')
            && !rest.is_empty()
        {
            prefix.push(a.clone());
            // A single flag like `-p` (without attached value `-p2222`) consumes the next arg.
            if rest.len() == 1 && TAKES_ARG.contains(rest) && i + 1 < args.len() {
                i += 1;
                prefix.push(args[i].clone());
            }
            i += 1;
            continue;
        }
        break;
    }
    (prefix, args.get(i).cloned(), args.get(i + 1..).unwrap_or_default().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_ssh_flags_host_and_remote_command() {
        let v = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            split_ssh_args(&v(&["tens"])),
            (vec![], Some("tens".into()), vec![])
        );
        assert_eq!(
            split_ssh_args(&v(&["-A", "-p", "2222", "boop@tens", "chicken", "--yolo"])),
            (
                v(&["-A", "-p", "2222"]),
                Some("boop@tens".into()),
                v(&["chicken", "--yolo"])
            )
        );
        assert_eq!(
            split_ssh_args(&v(&["-p2222", "-o", "ForwardAgent=yes", "tens"])),
            (
                v(&["-p2222", "-o", "ForwardAgent=yes"]),
                Some("tens".into()),
                vec![]
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn clipboard_image_roundtrips_over_unix_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("bridge.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let fake_png = b"\x89PNG\r\n\x1a\nFAKE_PNG_PAYLOAD";
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut op = [0u8; 4];
            s.read_exact(&mut op).unwrap();
            assert_eq!(&op, OP_CLIP);
            s.write_all(&[0u8, 3]).unwrap();
            s.write_all(b"png").unwrap();
            s.write_all(&(fake_png.len() as u32).to_be_bytes()).unwrap();
            s.write_all(fake_png).unwrap();
        });
        let dest = dir.path().join("image-1.png");
        let saved = fetch_clipboard_image_from(sock.to_str().unwrap(), &dest).unwrap();
        server.join().unwrap();
        assert_eq!(saved, dest);
        assert_eq!(std::fs::read(&saved).unwrap(), fake_png);
    }

    #[cfg(unix)]
    #[test]
    fn theme_query_roundtrips_over_unix_bridge() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("theme.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut op = [0u8; 4];
            s.read_exact(&mut op).unwrap();
            assert_eq!(&op, OP_THEME);
            s.write_all(&[1u8]).unwrap();
        });
        assert_eq!(query_remote_light_mode_from(sock.to_str().unwrap()), Some(true));
        server.join().unwrap();
    }
}
