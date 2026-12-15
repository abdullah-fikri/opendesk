//! Authenticated local IPC between the `opendesk mcp` stdio shim and the running OpenDesk app.
//!
//! Binds strictly to `127.0.0.1:0` and writes `{port, token}` to `mcp.ipc` inside the user's private config
//! directory (`0600` on Unix, user-profile ACL on Windows). Every connection must authenticate with the 256-bit
//! bearer token (constant-time comparison) before exchanging newline-delimited JSON-RPC 2.0 frames.

use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::infra::{logger, storage};

/// Maximum size of one JSON-RPC line accepted over IPC (4 MiB: fits base64 screenshots and file writes).
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
/// Handshake read timeout for a freshly connected local shim.
const AUTH_TIMEOUT: Duration = Duration::from_secs(5);

/// Connection descriptor stored in `mcp.ipc`.
#[derive(Serialize, Deserialize, Debug, Clone)]
struct Endpoint {
    port: u16,
    token: String,
    pid: u32,
}

/// Auth frame sent as the first line by `opendesk mcp`.
#[derive(Serialize, Deserialize)]
struct AuthHello {
    auth: String,
}

/// Handler invoked for each authenticated JSON-RPC line; returns `Some(response_line)` for requests and `None`
/// for notifications.
pub type LineHandler = Arc<dyn Fn(&str, &mut String) -> Option<String> + Send + Sync>;

/// Running local IPC server; dropping it stops accepting new clients and removes `mcp.ipc`.
pub struct Server {
    stop: Arc<AtomicBool>,
    addr: SocketAddr,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(self.addr);
        let _ = fs::remove_file(storage::mcp_ipc_path());
    }
}

/// Starts the local loopback IPC server and publishes its port and random bearer token in `mcp.ipc`.
pub fn start_server(handler: LineHandler) -> io::Result<Server> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let token = random_hex_token();
    let ep = Endpoint { port: addr.port(), token: token.clone(), pid: std::process::id() };
    let data = serde_json::to_vec(&ep).map_err(io::Error::other)?;
    storage::write_atomic_private(&storage::mcp_ipc_path(), &data)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    crate::infra::thread::spawn_named("mcp-ipc", move || {
        accept_loop(listener, token, handler, stop_flag);
    });
    logger::info("mcp", &format!("Local MCP IPC listening on 127.0.0.1:{}", addr.port()));
    Ok(Server { stop, addr })
}

fn accept_loop(listener: TcpListener, token: String, handler: LineHandler, stop: Arc<AtomicBool>) {
    for incoming in listener.incoming() {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = incoming else { continue };
        let tok = token.clone();
        let h = Arc::clone(&handler);
        let st = Arc::clone(&stop);
        crate::infra::thread::spawn_named("mcp-client", move || serve_client(stream, &tok, &h, &st));
    }
}

fn serve_client(stream: TcpStream, expected_token: &str, handler: &LineHandler, stop: &AtomicBool) {
    serve_client_with_timeout(stream, expected_token, handler, stop, AUTH_TIMEOUT);
}

fn serve_client_with_timeout(
    mut stream: TcpStream,
    expected_token: &str,
    handler: &LineHandler,
    stop: &AtomicBool,
    auth_timeout: Duration,
) {
    let _ = stream.set_nodelay(true);
    let Ok(reader_stream) = stream.try_clone() else { return };
    // Set and clear the timeout on `reader_stream` itself: on Windows, `try_clone()` duplicates the socket
    // handle and clearing SO_RCVTIMEO on `stream` alone can leave the 5s auth timeout active on the clone.
    let _ = reader_stream.set_read_timeout(Some(auth_timeout));
    let mut reader = BufReader::new(reader_stream);

    // SECURITY: require a valid bearer token from `mcp.ipc` before processing any JSON-RPC frame.
    let mut auth_line = String::new();
    if read_bounded_line(&mut reader, &mut auth_line, 4096).is_err() {
        return;
    }
    let Ok(hello) = serde_json::from_str::<AuthHello>(auth_line.trim()) else {
        return;
    };
    if !constant_time_eq(hello.auth.as_bytes(), expected_token.as_bytes()) {
        logger::warn("mcp", "Rejected local IPC client with invalid token.");
        return;
    }
    let _ = reader.get_ref().set_read_timeout(None);
    let _ = stream.set_read_timeout(None);

    let mut client_name = String::from("AI Agent");
    let mut line = String::new();
    while !stop.load(Ordering::SeqCst) {
        line.clear();
        match read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES) {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Some(resp) = handler(trimmed, &mut client_name)
                    && (stream.write_all(resp.as_bytes()).is_err()
                        || stream.write_all(b"\n").is_err()
                        || stream.flush().is_err())
                {
                    break;
                }
            }
        }
    }
}

/// Runs the `opendesk mcp` stdio-to-IPC bridge: reads MCP JSON-RPC lines from stdin, forwards them to the
/// running OpenDesk app over local loopback IPC, and writes responses to stdout.
pub fn run_stdio_bridge() -> i32 {
    let raw = match fs::read_to_string(storage::mcp_ipc_path()) {
        Ok(s) => s,
        Err(_) => {
            eprintln!("OpenDesk is not running (or MCP bridge is disabled in Settings -> AI Agents).");
            return 1;
        }
    };
    let ep: Endpoint = match serde_json::from_str(&raw) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("Unreadable OpenDesk MCP endpoint: {e}");
            return 1;
        }
    };
    let mut stream = match TcpStream::connect(("127.0.0.1", ep.port)) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("Could not connect to running OpenDesk app on 127.0.0.1:{}: {e}", ep.port);
            return 1;
        }
    };
    let _ = stream.set_nodelay(true);
    let hello = serde_json::to_string(&AuthHello { auth: ep.token }).unwrap_or_default();
    if stream.write_all(hello.as_bytes()).is_err() || stream.write_all(b"\n").is_err() || stream.flush().is_err() {
        eprintln!("Failed to authenticate with OpenDesk MCP bridge.");
        return 1;
    }

    let Ok(read_stream) = stream.try_clone() else {
        return 1;
    };
    let stdin_eof = Arc::new(AtomicBool::new(false));
    let stdin_eof_out = Arc::clone(&stdin_eof);
    // Forward server responses -> stdout on a background thread. If the app closes the IPC connection while
    // stdin is still open, exit immediately instead of staying alive as a zombie whose next tool call hangs.
    let out_thread = std::thread::spawn(move || {
        let mut reader = BufReader::new(read_stream);
        let mut stdout = io::stdout().lock();
        let mut line = String::new();
        while read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES).unwrap_or(0) > 0 {
            if stdout.write_all(line.as_bytes()).is_err() || stdout.flush().is_err() {
                break;
            }
            line.clear();
        }
        if !stdin_eof_out.load(Ordering::SeqCst) {
            std::process::exit(0);
        }
    });

    // Forward stdin -> server on this thread.
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let mut line = String::new();
    while read_bounded_line(&mut reader, &mut line, MAX_LINE_BYTES).unwrap_or(0) > 0 {
        if stream.write_all(line.as_bytes()).is_err() || stream.flush().is_err() {
            break;
        }
        line.clear();
    }
    stdin_eof.store(true, Ordering::SeqCst);
    let _ = stream.shutdown(std::net::Shutdown::Both);
    let _ = out_thread.join();
    0
}

fn read_bounded_line<R: BufRead>(reader: &mut R, buf: &mut String, max_bytes: usize) -> io::Result<usize> {
    let mut raw = Vec::new();
    loop {
        let avail = reader.fill_buf()?;
        if avail.is_empty() {
            break;
        }
        let pos = avail.iter().position(|&b| b == b'\n');
        let take = pos.map_or(avail.len(), |i| i + 1);
        if raw.len() + take > max_bytes {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "line exceeds limit"));
        }
        raw.extend_from_slice(&avail[..take]);
        reader.consume(take);
        if pos.is_some() {
            break;
        }
    }
    if raw.is_empty() {
        return Ok(0);
    }
    let s = String::from_utf8(raw).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let n = s.len();
    buf.push_str(&s);
    Ok(n)
}

fn random_hex_token() -> String {
    let mut bytes = [0u8; 32];
    let _ = getrandom::fill(&mut bytes);
    let mut out = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn constant_time_eq_checks_length_and_content() {
        assert!(constant_time_eq(b"secret", b"secret"));
        assert!(!constant_time_eq(b"secret", b"secrex"));
        assert!(!constant_time_eq(b"secret", b"short"));
    }

    #[test]
    fn ipc_server_rejects_bad_token_and_serves_valid_client() {
        let handler: LineHandler = Arc::new(|line, _| Some(format!("echo:{line}")));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = random_hex_token();
        let stop = Arc::new(AtomicBool::new(false));
        let st = Arc::clone(&stop);
        let tok = token.clone();
        std::thread::spawn(move || accept_loop(listener, tok, handler, st));

        // Bad token is disconnected without output.
        let mut bad = TcpStream::connect(addr).unwrap();
        writeln!(bad, r#"{{"auth":"wrong"}}"#).unwrap();
        writeln!(bad, "hello").unwrap();
        let mut resp = String::new();
        let _ = BufReader::new(bad).read_line(&mut resp);
        assert!(resp.is_empty());

        // Valid token receives responses.
        let mut good = TcpStream::connect(addr).unwrap();
        writeln!(good, r#"{{"auth":"{token}"}}"#).unwrap();
        writeln!(good, "ping").unwrap();
        let mut resp = String::new();
        BufReader::new(good).read_line(&mut resp).unwrap();
        assert_eq!(resp.trim(), "echo:ping");

        stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect(addr);
    }

    #[test]
    fn ipc_client_survives_idle_past_auth_timeout() {
        let handler: LineHandler = Arc::new(|line, _| Some(format!("echo:{line}")));
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let token = random_hex_token();
        let stop = Arc::new(AtomicBool::new(false));
        let st = Arc::clone(&stop);
        let tok = token.clone();
        std::thread::spawn(move || {
            if let Ok((stream, _)) = listener.accept() {
                serve_client_with_timeout(stream, &tok, &handler, &st, Duration::from_millis(80));
            }
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut reader = BufReader::new(client.try_clone().unwrap());
        writeln!(client, r#"{{"auth":"{token}"}}"#).unwrap();
        writeln!(client, "first").unwrap();
        let mut resp = String::new();
        reader.read_line(&mut resp).unwrap();
        assert_eq!(resp.trim(), "echo:first");

        // Stay idle well past the 80 ms auth timeout; the connection must remain open.
        std::thread::sleep(Duration::from_millis(220));
        writeln!(client, "second").unwrap();
        resp.clear();
        reader.read_line(&mut resp).unwrap();
        assert_eq!(resp.trim(), "echo:second");

        stop.store(true, Ordering::SeqCst);
    }
}
