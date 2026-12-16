//! Loopback-only WebSocket server (RFC 6455) for web front-ends.
//!
//! Pure-Rust implementation with zero extra Cargo dependencies:
//! - RFC 3174 SHA-1 for `Sec-WebSocket-Accept`
//! - Origin allowlist validation during HTTP Upgrade
//! - Token authentication backed by `<data_dir>/web.token` (mode 0600, reloaded
//!   on every auth attempt so `roadboard web-token --rotate` takes effect
//!   immediately)
//! - Envelope RPC dispatch (`{"req_id": N, "request": ...}`) routed through
//!   `daemon::dispatch` on `spawn_blocking`, plus live daemon event forwarding.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use base64::Engine;
use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};

use crate::daemon::App;
use crate::error::{RoadError, RoadResult};
use crate::paths::Paths;
use crate::protocol::{PROTOCOL_VERSION, Request, WEB_SNAPSHOT_CAPABILITY};

/// Maximum assembled payload size for a single WebSocket message (2 MiB).
pub const MAX_PAYLOAD_LEN: usize = 2 * 1024 * 1024;
/// Maximum HTTP upgrade header size (16 KiB).
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;
/// HTTP upgrade handshake read timeout.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Unauthenticated idle connection timeout (Close 4401).
const UNAUTH_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const WS_COORDINATOR_CAPABILITY: &str = "coordinator_handoff_v1";

// ---------------------------------------------------------------------------
// Bearer token management
// ---------------------------------------------------------------------------

/// Return the existing 64-hex web token from `<data_dir>/web.token`, creating
/// one atomically (mode 0600) if missing or malformed.
pub fn ensure_web_token(paths: &Paths) -> RoadResult<String> {
    let token_path = paths.web_token();
    if let Ok(raw) = std::fs::read_to_string(&token_path) {
        let trimmed = raw.trim();
        if is_valid_hex_token(trimmed) {
            enforce_owner_only(&token_path);
            return Ok(trimmed.to_string());
        }
    }
    rotate_web_token(paths)
}

/// Generate a fresh 32-byte (64 lowercase hex chars) token from `/dev/urandom`
/// and atomically replace `<data_dir>/web.token` with mode 0600.
pub fn rotate_web_token(paths: &Paths) -> RoadResult<String> {
    std::fs::create_dir_all(&paths.data_dir)?;
    let mut raw = [0u8; 32];
    let mut urandom = std::fs::File::open("/dev/urandom")?;
    urandom.read_exact(&mut raw)?;
    let hex = encode_hex_lower(&raw);

    let mut tmp = tempfile::NamedTempFile::new_in(&paths.data_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    tmp.write_all(hex.as_bytes())?;
    tmp.write_all(b"\n")?;
    tmp.as_file().sync_all()?;

    let dest = paths.web_token();
    tmp.persist(&dest)
        .map_err(|e| RoadError::Io(e.error))?;
    enforce_owner_only(&dest);
    Ok(hex)
}

fn read_web_token(paths: &Paths) -> Option<String> {
    let raw = std::fs::read_to_string(paths.web_token()).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.to_string())
}

fn verify_web_token(paths: &Paths, provided: &str) -> bool {
    let Some(expected) = read_web_token(paths) else {
        return false;
    };
    ct_eq(provided.trim().as_bytes(), expected.as_bytes())
}

fn is_valid_hex_token(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn enforce_owner_only(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            let mode = meta.permissions().mode() & 0o777;
            if mode != 0o600 {
                let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
            }
        }
    }
}

/// Constant-time byte-slice equality.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ---------------------------------------------------------------------------
// RFC 3174 SHA-1 & Sec-WebSocket-Accept
// ---------------------------------------------------------------------------

/// Pure-Rust RFC 3174 SHA-1 digest.
pub(crate) fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity(data.len() + 72);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 80];
    for chunk in msg.chunks_exact(64) {
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }

        let mut a = h0;
        let mut b = h1;
        let mut c = h2;
        let mut d = h3;
        let mut e = h4;

        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }

        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    out[0..4].copy_from_slice(&h0.to_be_bytes());
    out[4..8].copy_from_slice(&h1.to_be_bytes());
    out[8..12].copy_from_slice(&h2.to_be_bytes());
    out[12..16].copy_from_slice(&h3.to_be_bytes());
    out[16..20].copy_from_slice(&h4.to_be_bytes());
    out
}

/// Compute `Sec-WebSocket-Accept` per RFC 6455 §1.3.
pub(crate) fn ws_accept(key: &str) -> String {
    let mut input = String::with_capacity(key.len() + WS_GUID.len());
    input.push_str(key);
    input.push_str(WS_GUID);
    let digest = sha1(input.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(digest)
}

/// Exact case-insensitive Origin check ignoring trailing slashes.
pub(crate) fn origin_allowed(origin: &str, allowed: &[String]) -> bool {
    let norm = normalize_origin(origin);
    if norm.is_empty() {
        return false;
    }
    allowed.iter().any(|a| normalize_origin(a) == norm)
}

fn normalize_origin(s: &str) -> String {
    s.trim().trim_end_matches('/').to_ascii_lowercase()
}

// ---------------------------------------------------------------------------
// Server entrypoint
// ---------------------------------------------------------------------------

/// Bind a loopback-only TCP listener. Non-loopback addresses are rejected.
pub async fn bind_loopback(bind: &str) -> RoadResult<TcpListener> {
    let addr: SocketAddr = bind
        .parse()
        .map_err(|e| RoadError::Other(format!("invalid web.bind address {bind:?}: {e}")))?;
    if !addr.ip().is_loopback() {
        return Err(RoadError::Other(format!(
            "refusing to bind web socket on non-loopback address {addr}"
        )));
    }
    let listener = TcpListener::bind(addr).await?;
    Ok(listener)
}

/// Completion handle returned by [`spawn`] so the daemon can wait briefly for
/// the WebSocket server to drain open connections before exiting.
#[derive(Clone)]
pub struct WebWsHandle {
    done: Arc<(Mutex<bool>, Condvar)>,
}

impl WebWsHandle {
    /// Block until the WebSocket server thread exits or `timeout` elapses.
    /// Returns `true` if the server completed before the timeout.
    pub fn wait_timeout(&self, timeout: Duration) -> bool {
        let (lock, cv) = &*self.done;
        let done = lock.lock().unwrap_or_else(|e| e.into_inner());
        if *done {
            return true;
        }
        let (guard, _) = cv
            .wait_timeout_while(done, timeout, |d| !*d)
            .unwrap_or_else(|e| e.into_inner());
        *guard
    }
}

struct NotifyOnDrop(Arc<(Mutex<bool>, Condvar)>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        let (lock, cv) = &*self.0;
        let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
        *done = true;
        cv.notify_all();
    }
}

/// Spawn the WebSocket server on a dedicated background thread running a Tokio
/// runtime. Errors (e.g. non-loopback bind, port in use) are logged to
/// `<data_dir>/logs/web.log` without crashing the Unix socket daemon.
pub fn spawn(app: App, shutdown_rx: watch::Receiver<bool>) -> WebWsHandle {
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let handle = WebWsHandle { done: done.clone() };
    let done_thread = done.clone();
    let spawn_res = std::thread::Builder::new()
        .name("roadboard-web-ws".into())
        .spawn(move || {
            let _notify = NotifyOnDrop(done_thread);
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    log_web_error(&app.paths, &format!("tokio runtime init failed: {e}"));
                    return;
                }
            };
            rt.block_on(async move {
                if let Err(e) = ensure_web_token(&app.paths) {
                    log_web_error(&app.paths, &format!("ensure web.token failed: {e}"));
                    return;
                }
                let listener = match bind_loopback(&app.cfg.web.bind).await {
                    Ok(l) => l,
                    Err(e) => {
                        log_web_error(
                            &app.paths,
                            &format!("web ws bind {} failed: {e}", app.cfg.web.bind),
                        );
                        return;
                    }
                };
                serve_listener(listener, app, shutdown_rx).await;
            });
        });
    if spawn_res.is_err() {
        let (lock, cv) = &*done;
        let mut guard = lock.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        cv.notify_all();
    }
    handle
}

/// Serve WebSocket connections on an already-bound listener until `shutdown_rx`
/// signals `true`.
pub async fn serve_listener(
    listener: TcpListener,
    app: App,
    shutdown_rx: watch::Receiver<bool>,
) {
    serve_listener_with_idle_timeout(listener, app, shutdown_rx, UNAUTH_IDLE_TIMEOUT).await;
}

/// Same as [`serve_listener`], with a configurable unauthenticated idle timeout
/// (used by tests to verify 4401 timeout without waiting 15s).
pub async fn serve_listener_with_idle_timeout(
    listener: TcpListener,
    app: App,
    mut shutdown_rx: watch::Receiver<bool>,
    unauth_idle_timeout: Duration,
) {
    let mut handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let conn_seq = AtomicU64::new(0);

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _peer)) => {
                        let _ = stream.set_nodelay(true);
                        let app_c = app.clone();
                        let s_rx = shutdown_rx.clone();
                        let _id = conn_seq.fetch_add(1, Ordering::Relaxed);
                        handles.retain(|h| !h.is_finished());
                        handles.push(tokio::spawn(async move {
                            handle_ws_connection(stream, app_c, s_rx, unauth_idle_timeout).await;
                        }));
                    }
                    Err(e) => {
                        log_web_error(&app.paths, &format!("accept failed: {e}"));
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }

    // Wait briefly for open clients to flush their Close 1001 frames.
    let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    for mut h in handles {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        if rem.is_zero() {
            h.abort();
        } else if tokio::time::timeout(rem, &mut h).await.is_err() {
            h.abort();
        }
    }
}

fn log_web_error(paths: &Paths, msg: &str) {
    let _ = std::fs::create_dir_all(paths.log_dir());
    let path = paths.log_dir().join("web.log");
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let ts = jiff::Timestamp::now();
        let _ = writeln!(f, "[{ts}] {msg}");
    }
}

// ---------------------------------------------------------------------------
// HTTP Upgrade handshake
// ---------------------------------------------------------------------------

enum HandshakeError {
    Forbidden,
    NotFound,
    BadRequest,
    Io,
}

async fn perform_handshake(
    reader: &mut BufReader<OwnedReadHalf>,
    writer: &mut OwnedWriteHalf,
    allowed_origins: &[String],
) -> Result<(), HandshakeError> {
    let deadline = tokio::time::Instant::now() + HANDSHAKE_TIMEOUT;
    let mut total_bytes = 0usize;
    let mut lines: Vec<String> = Vec::new();
    let mut buf = Vec::new();

    loop {
        buf.clear();
        let remaining = MAX_HTTP_HEADER_BYTES.saturating_sub(total_bytes);
        let max_read = (remaining + 1) as u64;
        let n = match tokio::time::timeout_at(
            deadline,
            (&mut *reader).take(max_read).read_until(b'\n', &mut buf),
        )
        .await
        {
            Ok(Ok(n)) => n,
            _ => return Err(HandshakeError::Io),
        };
        if n == 0 {
            return Err(HandshakeError::Io);
        }
        total_bytes += n;
        if total_bytes > MAX_HTTP_HEADER_BYTES {
            let _ = write_http_error(writer, 400, "Bad Request").await;
            return Err(HandshakeError::BadRequest);
        }
        if !buf.ends_with(b"\n") {
            return Err(HandshakeError::Io);
        }
        let line = match std::str::from_utf8(&buf) {
            Ok(s) => s.trim_end_matches(['\r', '\n']),
            Err(_) => {
                let _ = write_http_error(writer, 400, "Bad Request").await;
                return Err(HandshakeError::BadRequest);
            }
        };
        if line.is_empty() {
            break;
        }
        lines.push(line.to_string());
    }

    let Some(request_line) = lines.first() else {
        let _ = write_http_error(writer, 400, "Bad Request").await;
        return Err(HandshakeError::BadRequest);
    };

    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("");

    if method != "GET" || !version.starts_with("HTTP/1.") {
        let _ = write_http_error(writer, 400, "Bad Request").await;
        return Err(HandshakeError::BadRequest);
    }

    let path = target.split('?').next().unwrap_or(target);
    if path != "/ws" && path != "/" {
        let _ = write_http_error(writer, 404, "Not Found").await;
        return Err(HandshakeError::NotFound);
    }

    let mut headers: HashMap<String, String> = HashMap::new();
    for line in &lines[1..] {
        let Some((name, val)) = line.split_once(':') else {
            let _ = write_http_error(writer, 400, "Bad Request").await;
            return Err(HandshakeError::BadRequest);
        };
        let key = name.trim().to_ascii_lowercase();
        let val = val.trim().to_string();
        headers
            .entry(key)
            .and_modify(|existing| {
                existing.push_str(", ");
                existing.push_str(&val);
            })
            .or_insert(val);
    }

    // Validate Origin header if present. Missing Origin is allowed.
    if let Some(origin) = headers.get("origin")
        && !origin_allowed(origin, allowed_origins)
    {
        let _ = write_http_error(writer, 403, "Forbidden").await;
        return Err(HandshakeError::Forbidden);
    }

    let upgrade_ok = headers
        .get("upgrade")
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("websocket"));
    let conn_ok = headers.get("connection").is_some_and(|v| {
        v.split(',')
            .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
    });
    let version_ok = headers
        .get("sec-websocket-version")
        .is_some_and(|v| v.trim() == "13");
    let key = headers
        .get("sec-websocket-key")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty());

    if !upgrade_ok || !conn_ok || !version_ok || key.is_none() {
        let _ = write_http_error(writer, 400, "Bad Request").await;
        return Err(HandshakeError::BadRequest);
    }

    let accept = ws_accept(key.unwrap());
    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\n\
         Connection: Upgrade\r\n\
         Sec-WebSocket-Accept: {accept}\r\n\
         \r\n"
    );
    writer
        .write_all(response.as_bytes())
        .await
        .map_err(|_| HandshakeError::Io)?;
    writer.flush().await.map_err(|_| HandshakeError::Io)?;
    Ok(())
}

async fn write_http_error(
    writer: &mut OwnedWriteHalf,
    status: u16,
    reason: &str,
) -> std::io::Result<()> {
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Length: 0\r\n\
         Connection: close\r\n\
         \r\n"
    );
    writer.write_all(resp.as_bytes()).await?;
    writer.flush().await
}

// ---------------------------------------------------------------------------
// RFC 6455 frame codec
// ---------------------------------------------------------------------------

enum ReaderItem {
    Text(String),
    Ping(Vec<u8>),
    Close(Option<u16>),
    ProtocolError(u16, &'static str),
    Eof,
}

async fn run_ws_reader(mut reader: BufReader<OwnedReadHalf>, tx: mpsc::Sender<ReaderItem>) {
    let mut in_fragment = false;
    let mut frag_buf: Vec<u8> = Vec::new();

    loop {
        let mut hdr = [0u8; 2];
        match reader.read_exact(&mut hdr).await {
            Ok(_) => {}
            Err(_) => {
                let _ = tx.send(ReaderItem::Eof).await;
                return;
            }
        }

        let fin = (hdr[0] & 0x80) != 0;
        let rsv = hdr[0] & 0x70;
        let opcode = hdr[0] & 0x0F;
        let masked = (hdr[1] & 0x80) != 0;
        let len7 = hdr[1] & 0x7F;

        if rsv != 0 {
            let _ = tx
                .send(ReaderItem::ProtocolError(1002, "reserved bits set"))
                .await;
            return;
        }
        if !masked {
            let _ = tx
                .send(ReaderItem::ProtocolError(1002, "client frame must be masked"))
                .await;
            return;
        }

        let payload_len: u64 = match len7 {
            0..=125 => len7 as u64,
            126 => {
                let mut ext = [0u8; 2];
                if reader.read_exact(&mut ext).await.is_err() {
                    let _ = tx.send(ReaderItem::Eof).await;
                    return;
                }
                u16::from_be_bytes(ext) as u64
            }
            127 => {
                let mut ext = [0u8; 8];
                if reader.read_exact(&mut ext).await.is_err() {
                    let _ = tx.send(ReaderItem::Eof).await;
                    return;
                }
                let n = u64::from_be_bytes(ext);
                if (n & (1u64 << 63)) != 0 {
                    let _ = tx
                        .send(ReaderItem::ProtocolError(1002, "invalid 64-bit length"))
                        .await;
                    return;
                }
                n
            }
            _ => unreachable!(),
        };

        let is_control = opcode >= 0x8;
        if is_control {
            if !fin || payload_len > 125 {
                let _ = tx
                    .send(ReaderItem::ProtocolError(1002, "invalid control frame"))
                    .await;
                return;
            }
        } else {
            if opcode == 0x2 {
                let _ = tx
                    .send(ReaderItem::ProtocolError(1003, "binary frames unsupported"))
                    .await;
                return;
            }
            if !matches!(opcode, 0x0 | 0x1) {
                let _ = tx
                    .send(ReaderItem::ProtocolError(1002, "unknown opcode"))
                    .await;
                return;
            }
            if payload_len > MAX_PAYLOAD_LEN as u64 {
                let _ = tx
                    .send(ReaderItem::ProtocolError(1009, "message too large"))
                    .await;
                return;
            }
            if opcode == 0x0 && frag_buf.len().saturating_add(payload_len as usize) > MAX_PAYLOAD_LEN
            {
                let _ = tx
                    .send(ReaderItem::ProtocolError(1009, "message too large"))
                    .await;
                return;
            }
        }

        let mut mask = [0u8; 4];
        if reader.read_exact(&mut mask).await.is_err() {
            let _ = tx.send(ReaderItem::Eof).await;
            return;
        }

        let mut payload = vec![0u8; payload_len as usize];
        if !payload.is_empty() && reader.read_exact(&mut payload).await.is_err() {
            let _ = tx.send(ReaderItem::Eof).await;
            return;
        }
        for (i, b) in payload.iter_mut().enumerate() {
            *b ^= mask[i & 3];
        }

        match opcode {
            0x8 => {
                // Close frame
                if payload.len() == 1 {
                    let _ = tx
                        .send(ReaderItem::ProtocolError(1002, "invalid close payload"))
                        .await;
                    return;
                }
                if payload.len() >= 2 && std::str::from_utf8(&payload[2..]).is_err() {
                    let _ = tx
                        .send(ReaderItem::ProtocolError(1007, "invalid close reason utf-8"))
                        .await;
                    return;
                }
                let code = if payload.len() >= 2 {
                    Some(u16::from_be_bytes([payload[0], payload[1]]))
                } else {
                    None
                };
                let _ = tx.send(ReaderItem::Close(code)).await;
                return;
            }
            0x9 => {
                // Ping — forward immediately even during fragmentation.
                if tx.send(ReaderItem::Ping(payload)).await.is_err() {
                    return;
                }
            }
            0xA => {
                // Pong — ignore.
            }
            0x1 => {
                if in_fragment {
                    let _ = tx
                        .send(ReaderItem::ProtocolError(
                            1002,
                            "unexpected text frame during fragmentation",
                        ))
                        .await;
                    return;
                }
                if fin {
                    match String::from_utf8(payload) {
                        Ok(s) => {
                            if tx.send(ReaderItem::Text(s)).await.is_err() {
                                return;
                            }
                        }
                        Err(_) => {
                            let _ = tx
                                .send(ReaderItem::ProtocolError(1007, "invalid utf-8"))
                                .await;
                            return;
                        }
                    }
                } else {
                    in_fragment = true;
                    frag_buf = payload;
                }
            }
            0x0 => {
                if !in_fragment {
                    let _ = tx
                        .send(ReaderItem::ProtocolError(
                            1002,
                            "unexpected continuation frame",
                        ))
                        .await;
                    return;
                }
                frag_buf.extend_from_slice(&payload);
                if fin {
                    in_fragment = false;
                    let assembled = std::mem::take(&mut frag_buf);
                    match String::from_utf8(assembled) {
                        Ok(s) => {
                            if tx.send(ReaderItem::Text(s)).await.is_err() {
                                return;
                            }
                        }
                        Err(_) => {
                            let _ = tx
                                .send(ReaderItem::ProtocolError(1007, "invalid utf-8"))
                                .await;
                            return;
                        }
                    }
                }
            }
            _ => {
                let _ = tx
                    .send(ReaderItem::ProtocolError(1002, "unknown opcode"))
                    .await;
                return;
            }
        }
    }
}

async fn write_ws_frame(
    writer: &mut OwnedWriteHalf,
    opcode: u8,
    payload: &[u8],
) -> std::io::Result<()> {
    let mut header = [0u8; 10];
    header[0] = 0x80 | (opcode & 0x0F);
    let len = payload.len();
    let hdr_len = if len < 126 {
        header[1] = len as u8;
        2
    } else if len <= u16::MAX as usize {
        header[1] = 126;
        header[2..4].copy_from_slice(&(len as u16).to_be_bytes());
        4
    } else {
        header[1] = 127;
        header[2..10].copy_from_slice(&(len as u64).to_be_bytes());
        10
    };
    writer.write_all(&header[..hdr_len]).await?;
    if !payload.is_empty() {
        writer.write_all(payload).await?;
    }
    writer.flush().await
}

async fn write_ws_text(writer: &mut OwnedWriteHalf, text: &str) -> std::io::Result<()> {
    write_ws_frame(writer, 0x1, text.as_bytes()).await
}

async fn write_ws_pong(writer: &mut OwnedWriteHalf, payload: &[u8]) -> std::io::Result<()> {
    write_ws_frame(writer, 0xA, payload).await
}

async fn write_ws_close(
    writer: &mut OwnedWriteHalf,
    code: u16,
    reason: &str,
) -> std::io::Result<()> {
    let mut payload = Vec::with_capacity(2 + reason.len());
    payload.extend_from_slice(&code.to_be_bytes());
    let max_reason = reason.len().min(123);
    payload.extend_from_slice(&reason.as_bytes()[..max_reason]);
    write_ws_frame(writer, 0x8, &payload).await
}

// ---------------------------------------------------------------------------
// Connection state machine
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ClientEnvelope {
    req_id: Option<u64>,
    #[serde(default)]
    auth: Option<AuthPayload>,
    #[serde(default)]
    request: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct AuthPayload {
    token: String,
}

struct SubGuard(u64);

impl Drop for SubGuard {
    fn drop(&mut self) {
        crate::events::unsubscribe(self.0);
    }
}

struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn handle_ws_connection(
    stream: TcpStream,
    app: App,
    mut shutdown_rx: watch::Receiver<bool>,
    unauth_idle_timeout: Duration,
) {
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    if perform_handshake(&mut reader, &mut writer, &app.cfg.web.allowed_origins)
        .await
        .is_err()
    {
        return;
    }

    // Immediately send hello event frame upon upgrade.
    let hello = serde_json::json!({
        "id": serde_json::Value::Null,
        "ok": true,
        "event": "hello",
        "result": {
            "server": "roadboard",
            "version": env!("CARGO_PKG_VERSION"),
            "protocol": PROTOCOL_VERSION,
            "auth_required": true,
        }
    });
    if write_ws_text(&mut writer, &hello.to_string()).await.is_err() {
        return;
    }

    // Dedicated reader task keeps frame parsing 100% cancel-safe under select!.
    // Wrapped in AbortOnDrop so aborting/dropping this connection task always
    // cancels the reader immediately.
    let (reader_tx, mut reader_rx) = mpsc::channel::<ReaderItem>(32);
    let _reader_task = AbortOnDrop(tokio::spawn(run_ws_reader(reader, reader_tx)));

    // ---- Phase 1: Unauthenticated loop -------------------------------------
    // Single fixed deadline for the entire unauthenticated phase so repeated
    // pings, malformed envelopes, or rejected RPCs cannot extend the window.
    let auth_deadline = tokio::time::sleep(unauth_idle_timeout);
    tokio::pin!(auth_deadline);

    let authed = loop {
        if *shutdown_rx.borrow() {
            let _ = write_ws_close(&mut writer, 1001, "server shutting down").await;
            break false;
        }

        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    let _ = write_ws_close(&mut writer, 1001, "server shutting down").await;
                    break false;
                }
            }
            _ = &mut auth_deadline => {
                let _ = write_ws_close(&mut writer, 4401, "authentication timeout").await;
                break false;
            }
            item = reader_rx.recv() => {
                match item {
                    Some(ReaderItem::Ping(payload)) => {
                        if write_ws_pong(&mut writer, &payload).await.is_err() {
                            break false;
                        }
                    }
                    Some(ReaderItem::Close(code)) => {
                        let _ = write_ws_close(&mut writer, code.unwrap_or(1000), "").await;
                        break false;
                    }
                    Some(ReaderItem::ProtocolError(code, reason)) => {
                        let _ = write_ws_close(&mut writer, code, reason).await;
                        break false;
                    }
                    Some(ReaderItem::Eof) | None => break false,
                    Some(ReaderItem::Text(text)) => {
                        let env = match serde_json::from_str::<ClientEnvelope>(&text) {
                            Ok(e) => e,
                            Err(e) => {
                                let err_frame = make_error(None, "invalid_request", &format!("malformed envelope: {e}"));
                                if write_ws_text(&mut writer, &err_frame).await.is_err() {
                                    break false;
                                }
                                continue;
                            }
                        };
                        if let Some(auth) = env.auth {
                            if verify_web_token(&app.paths, &auth.token) {
                                // Subscribe BEFORE sending auth success so no subsequent event is missed.
                                // Guard immediately so cancellation during write_ws_text unsubscribes.
                                let (sub_id, event_rx) = crate::events::subscribe_async();
                                let sub_guard = SubGuard(sub_id);
                                let ok_frame = serde_json::json!({
                                    "id": env.req_id,
                                    "ok": true,
                                    "result": {
                                        "authenticated": true,
                                        "server": "roadboard",
                                        "version": env!("CARGO_PKG_VERSION"),
                                        "protocol": PROTOCOL_VERSION,
                                        "capabilities": [
                                            WS_COORDINATOR_CAPABILITY,
                                            WEB_SNAPSHOT_CAPABILITY,
                                        ],
                                    }
                                });
                                if write_ws_text(&mut writer, &ok_frame.to_string()).await.is_err() {
                                    break false;
                                }
                                // Enter authenticated phase with the live subscription.
                                run_authenticated_loop(
                                    &app,
                                    &mut writer,
                                    &mut reader_rx,
                                    sub_guard,
                                    event_rx,
                                    &mut shutdown_rx,
                                ).await;
                                break true;
                            } else {
                                let err_frame = make_error(env.req_id, "unauthorized", "invalid token");
                                let _ = write_ws_text(&mut writer, &err_frame).await;
                                let _ = write_ws_close(&mut writer, 4401, "invalid token").await;
                                break false;
                            }
                        } else if let Some(req_val) = env.request {
                            let is_ping = req_val
                                .get("type")
                                .and_then(|t| t.as_str())
                                == Some("ping");
                            if is_ping {
                                let ok_frame = serde_json::json!({
                                    "id": env.req_id,
                                    "ok": true,
                                    "result": { "ok": true },
                                });
                                if write_ws_text(&mut writer, &ok_frame.to_string()).await.is_err() {
                                    break false;
                                }
                            } else {
                                let err_frame = make_error(
                                    env.req_id,
                                    "unauthorized",
                                    "authentication required",
                                );
                                if write_ws_text(&mut writer, &err_frame).await.is_err() {
                                    break false;
                                }
                            }
                        } else {
                            let err_frame = make_error(
                                env.req_id,
                                "invalid_request",
                                "expected auth or request field",
                            );
                            if write_ws_text(&mut writer, &err_frame).await.is_err() {
                                break false;
                            }
                        }
                    }
                }
            }
        }
    };

    let _ = authed;
}

async fn run_authenticated_loop(
    app: &App,
    writer: &mut OwnedWriteHalf,
    reader_rx: &mut mpsc::Receiver<ReaderItem>,
    _sub_guard: SubGuard,
    mut event_rx: mpsc::UnboundedReceiver<String>,
    shutdown_rx: &mut watch::Receiver<bool>,
) {
    loop {
        if *shutdown_rx.borrow() {
            let _ = write_ws_close(writer, 1001, "server shutting down").await;
            return;
        }
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    let _ = write_ws_close(writer, 1001, "server shutting down").await;
                    return;
                }
            }
            ev = event_rx.recv() => {
                match ev {
                    Some(raw) => {
                        if let Some(frame) = format_ws_event(&raw)
                            && write_ws_text(writer, &frame).await.is_err()
                        {
                            return;
                        }
                    }
                    None => return,
                }
            }
            item = reader_rx.recv() => {
                match item {
                    Some(ReaderItem::Ping(payload)) => {
                        if write_ws_pong(writer, &payload).await.is_err() {
                            return;
                        }
                    }
                    Some(ReaderItem::Close(code)) => {
                        let _ = write_ws_close(writer, code.unwrap_or(1000), "").await;
                        return;
                    }
                    Some(ReaderItem::ProtocolError(code, reason)) => {
                        let _ = write_ws_close(writer, code, reason).await;
                        return;
                    }
                    Some(ReaderItem::Eof) | None => return,
                    Some(ReaderItem::Text(text)) => {
                        let env = match serde_json::from_str::<ClientEnvelope>(&text) {
                            Ok(e) => e,
                            Err(e) => {
                                let err_frame = make_error(
                                    None,
                                    "invalid_request",
                                    &format!("malformed envelope: {e}"),
                                );
                                if write_ws_text(writer, &err_frame).await.is_err() {
                                    return;
                                }
                                continue;
                            }
                        };
                        if let Some(auth) = env.auth {
                            if verify_web_token(&app.paths, &auth.token) {
                                let ok_frame = serde_json::json!({
                                    "id": env.req_id,
                                    "ok": true,
                                    "result": {
                                        "authenticated": true,
                                        "server": "roadboard",
                                        "version": env!("CARGO_PKG_VERSION"),
                                        "protocol": PROTOCOL_VERSION,
                                        "capabilities": [
                                            WS_COORDINATOR_CAPABILITY,
                                            WEB_SNAPSHOT_CAPABILITY,
                                        ],
                                    }
                                });
                                if write_ws_text(writer, &ok_frame.to_string()).await.is_err() {
                                    return;
                                }
                            } else {
                                let err_frame = make_error(env.req_id, "unauthorized", "invalid token");
                                let _ = write_ws_text(writer, &err_frame).await;
                                let _ = write_ws_close(writer, 4401, "invalid token").await;
                                return;
                            }
                            continue;
                        }

                        let Some(req_val) = env.request else {
                            let err_frame = make_error(
                                env.req_id,
                                "invalid_request",
                                "expected request field",
                            );
                            if write_ws_text(writer, &err_frame).await.is_err() {
                                return;
                            }
                            continue;
                        };

                        let normalized = normalize_request_value(req_val);
                        let req = match serde_json::from_value::<Request>(normalized) {
                            Ok(r) => r,
                            Err(e) => {
                                let err_frame = make_error(
                                    env.req_id,
                                    "invalid_request",
                                    &format!("malformed request: {e}"),
                                );
                                if write_ws_text(writer, &err_frame).await.is_err() {
                                    return;
                                }
                                continue;
                            }
                        };

                        let local_files = matches!(&req, Request::Attachments { .. })
                            || matches!(&req, Request::HandoffToCoordinator { attachments, .. } if !attachments.is_empty());
                        if matches!(req, Request::Shutdown) || local_files {
                            let err_frame = make_error(
                                env.req_id,
                                "forbidden",
                                if local_files { "attachments are unix-socket only" } else { "shutdown is unix-socket only" },
                            );
                            if write_ws_text(writer, &err_frame).await.is_err() {
                                return;
                            }
                            continue;
                        }

                        let app_clone = app.clone();
                        let req_clone = req.clone();
                        let dispatched = tokio::task::spawn_blocking(move || {
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                crate::daemon::dispatch(&app_clone, &req_clone)
                            }))
                        })
                        .await;

                        match dispatched {
                            Ok(Ok(Ok(val))) => {
                                let ok_frame = serde_json::json!({
                                    "id": env.req_id,
                                    "ok": true,
                                    "result": val,
                                });
                                if write_ws_text(writer, &ok_frame.to_string()).await.is_err() {
                                    return;
                                }
                                crate::events::emit_for(&req);
                            }
                            Ok(Ok(Err(e))) => {
                                let code = error_code(&e);
                                let err_frame = make_error(env.req_id, code, &e.to_string());
                                if write_ws_text(writer, &err_frame).await.is_err() {
                                    return;
                                }
                            }
                            Ok(Err(_)) | Err(_) => {
                                let err_frame = make_error(env.req_id, "panic", "handler panicked");
                                if write_ws_text(writer, &err_frame).await.is_err() {
                                    return;
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Accept shorthand `"id": "r12"` in `set_mark` / `open_detail` requests in
/// addition to canonical `"target": {"id": "r12"}`.
fn normalize_request_value(mut v: serde_json::Value) -> serde_json::Value {
    if let Some(obj) = v.as_object_mut() {
        let is_target_req = matches!(
            obj.get("type").and_then(|t| t.as_str()),
            Some("set_mark" | "open_detail")
        );
        if is_target_req
            && !obj.contains_key("target")
            && let Some(id_val) = obj.remove("id")
        {
            obj.insert("target".into(), serde_json::json!({ "id": id_val }));
        }
    }
    v
}

fn format_ws_event(raw: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let name = v.get("event")?.as_str()?;
    let mut out = serde_json::json!({
        "id": serde_json::Value::Null,
        "ok": true,
        "event": name,
    });
    if let Some(res) = v.get("result") {
        out["result"] = res.clone();
    }
    serde_json::to_string(&out).ok()
}

fn make_error(req_id: Option<u64>, code: &str, message: &str) -> String {
    serde_json::json!({
        "id": req_id,
        "ok": false,
        "error": {
            "code": code,
            "message": message,
        }
    })
    .to_string()
}

fn error_code(e: &RoadError) -> &'static str {
    match e {
        RoadError::Stale(_) => "stale",
        RoadError::NotFound(_) => "not_found",
        RoadError::NoId(_) => "no_id",
        RoadError::Dispatch(_) => "dispatch",
        RoadError::Protocol(_) => "protocol",
        _ => "failed",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc6455_section_1_3_accept_vector() {
        // RFC 6455 §1.3 test vector
        assert_eq!(
            ws_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }

    #[test]
    fn sha1_standard_vectors() {
        assert_eq!(
            encode_hex_lower(&sha1(b"")),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
        assert_eq!(
            encode_hex_lower(&sha1(b"abc")),
            "a9993e364706816aba3e25717850c26c9cd0d89d"
        );
        assert_eq!(
            encode_hex_lower(&sha1(
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"
            )),
            "84983e441c3bd26ebaae4aa1f95129e5e54670f1"
        );
    }

    #[test]
    fn origin_matching_normalizes_case_and_trailing_slash() {
        let allowed = vec![
            "https://herdr-mldev.byted.org".to_string(),
            "http://127.0.0.1:7317/".to_string(),
        ];
        assert!(origin_allowed("https://herdr-mldev.byted.org", &allowed));
        assert!(origin_allowed("HTTPS://HERDR-MLDEV.BYTED.ORG/", &allowed));
        assert!(origin_allowed("http://127.0.0.1:7317", &allowed));
        assert!(origin_allowed("http://127.0.0.1:7317///", &allowed));
        assert!(!origin_allowed("https://evil.example.com", &allowed));
        assert!(!origin_allowed(
            "https://herdr-mldev.byted.org.evil.com",
            &allowed
        ));
        assert!(!origin_allowed("", &allowed));
    }

    #[test]
    fn token_ensure_and_rotate_are_64_hex_and_0600() {
        let tmp = tempfile::tempdir().unwrap();
        let paths = Paths {
            data_dir: tmp.path().join("data"),
            config_dir: tmp.path().join("cfg"),
        };
        let t1 = ensure_web_token(&paths).unwrap();
        assert_eq!(t1.len(), 64);
        assert!(is_valid_hex_token(&t1));
        assert!(verify_web_token(&paths, &t1));

        // Ensure is idempotent.
        let t1_again = ensure_web_token(&paths).unwrap();
        assert_eq!(t1, t1_again);

        // Mode is 0600.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(paths.web_token())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Rotate changes token immediately.
        let t2 = rotate_web_token(&paths).unwrap();
        assert_eq!(t2.len(), 64);
        assert_ne!(t1, t2);
        assert!(!verify_web_token(&paths, &t1));
        assert!(verify_web_token(&paths, &t2));
    }

    #[tokio::test]
    async fn bind_loopback_rejects_non_loopback_addresses() {
        assert!(bind_loopback("0.0.0.0:7319").await.is_err());
        assert!(bind_loopback("192.168.1.10:7319").await.is_err());
        assert!(bind_loopback("[::]:7319").await.is_err());
        assert!(bind_loopback("not-an-addr").await.is_err());

        // Loopback ephemeral port succeeds.
        let listener = bind_loopback("127.0.0.1:0").await.unwrap();
        assert!(listener.local_addr().unwrap().ip().is_loopback());
    }
}
