//! E2E remote-CLI and agent tool execution (`domain::mcp::RemoteCliMsg`).
//!
//! Host side executes authorized shell, filesystem and screenshot requests from the current session's viewer;
//! viewer side correlates request IDs and awaits replies so the MCP server can answer tool calls synchronously.
//!
//! SECURITY: a host serves requests only from its active session's viewer (`ctx.partner()`), enforces
//! `host_accept_remote_cli` and `host_allow_elevated` from `mcp.json`, bounds runtime and output size, kills
//! timed-out process trees, and logs every execution to the local trace.

use std::collections::HashMap;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use core_engine::capture::{DesktopCapturer, enumerate_monitors};
use core_engine::codec::{JpegEncoder, to_base64};
use parking_lot::Mutex;
use serde_json::Value;

use crate::domain::mcp::{
    CliDirEntry, MAX_COMMAND_TIMEOUT_SECS, MAX_FILE_READ_BYTES, MAX_OUTPUT_BYTES, MIN_COMMAND_TIMEOUT_SECS,
    RemoteCliMsg,
};
use crate::infra::{logger, storage, user_scope};
use crate::protocol::Outgoing;
use crate::service::context::{AppContext, Ctx};

type PendingMap = HashMap<u64, (String, Sender<RemoteCliMsg>)>;

static NEXT_REQ: AtomicU64 = AtomicU64::new(1);
static PENDING: Mutex<Option<PendingMap>> = Mutex::new(None);

/// Sends a remote-CLI request to `partner` and blocks until the matching reply arrives or `timeout` elapses.
pub fn call(ctx: &AppContext, partner: &str, mut msg: RemoteCliMsg, timeout: Duration) -> Result<RemoteCliMsg, String> {
    let req = NEXT_REQ.fetch_add(1, Ordering::Relaxed);
    set_req(&mut msg, req);
    let (tx, rx) = mpsc::channel();
    {
        let mut guard = PENDING.lock();
        guard.get_or_insert_with(HashMap::new).insert(req, (partner.to_string(), tx));
    }
    let payload = msg.encode();
    if ctx.outbox.send(Outgoing::RemoteCli { target: partner.to_string(), payload }).is_err() {
        remove_pending(req);
        return Err("Relay connection is not running.".into());
    }
    match rx.recv_timeout(timeout) {
        Ok(reply) => Ok(reply),
        Err(_) => {
            remove_pending(req);
            Err(format!("Timed out waiting for host {partner} after {} s.", timeout.as_secs()))
        }
    }
}

fn remove_pending(req: u64) {
    if let Some(map) = PENDING.lock().as_mut() {
        map.remove(&req);
    }
}

fn set_req(msg: &mut RemoteCliMsg, id: u64) {
    match msg {
        RemoteCliMsg::Exec { req, .. }
        | RemoteCliMsg::ExecResult { req, .. }
        | RemoteCliMsg::ListDir { req, .. }
        | RemoteCliMsg::ListDirResult { req, .. }
        | RemoteCliMsg::ReadFile { req, .. }
        | RemoteCliMsg::ReadFileResult { req, .. }
        | RemoteCliMsg::WriteFile { req, .. }
        | RemoteCliMsg::WriteFileResult { req, .. }
        | RemoteCliMsg::Screenshot { req }
        | RemoteCliMsg::ScreenshotResult { req, .. } => *req = id,
    }
}

/// Handles a decoded `InputEvent::RemoteCli` received over the E2E-sealed relay socket.
pub fn on_event(ctx: &Ctx, from: &str, value: Value) {
    let Ok(msg) = serde_json::from_value::<RemoteCliMsg>(value) else { return };
    dispatch(ctx, from, msg);
}

/// Handles a raw `MSG_REMOTE_CLI` payload received over a direct P2P or file-channel stream.
pub fn on_message(ctx: &Ctx, from: &str, payload: &[u8]) {
    let Some(msg) = RemoteCliMsg::decode(payload) else { return };
    dispatch(ctx, from, msg);
}

fn dispatch(ctx: &Ctx, from: &str, msg: RemoteCliMsg) {
    match msg {
        RemoteCliMsg::ExecResult { .. }
        | RemoteCliMsg::ListDirResult { .. }
        | RemoteCliMsg::ReadFileResult { .. }
        | RemoteCliMsg::WriteFileResult { .. }
        | RemoteCliMsg::ScreenshotResult { .. } => {
            let req = msg.req();
            let entry = PENDING
                .lock()
                .as_mut()
                .and_then(|map| if map.get(&req).is_some_and(|(p, _)| p == from) { map.remove(&req) } else { None });
            if let Some((_, tx)) = entry {
                let _ = tx.send(msg);
            }
        }
        request => {
            // SECURITY: serve only the active viewer controlling this host.
            if !ctx.is_hosting() || ctx.partner() != from {
                logger::warn("remote_cli", &format!("Rejected remote-CLI request from non-partner {from}."));
                return;
            }
            let ctx = std::sync::Arc::clone(ctx);
            let partner = from.to_string();
            crate::infra::thread::spawn_named("remote-cli-exec", move || {
                let reply = handle_host_request(&ctx, &partner, request);
                let _ = ctx.outbox.send(Outgoing::RemoteCli { target: partner, payload: reply.encode() });
            });
        }
    }
}

fn handle_host_request(ctx: &AppContext, from: &str, req: RemoteCliMsg) -> RemoteCliMsg {
    let cfg = storage::load_mcp_config();
    if !cfg.host_accept_remote_cli {
        return reject_reply(&req, "Remote CLI is disabled on this host (Settings -> AI Agents).".into());
    }
    match req {
        RemoteCliMsg::Exec { req, command, shell, cwd, timeout_secs, elevated, max_output_bytes } => {
            if elevated && !cfg.host_allow_elevated {
                return RemoteCliMsg::ExecResult {
                    req,
                    exit_code: -1,
                    stdout: String::new(),
                    stderr: String::new(),
                    truncated: false,
                    duration_ms: 0,
                    error: Some("Administrator/elevated Remote CLI is disabled on this host.".into()),
                };
            }
            let timeout =
                Duration::from_secs(timeout_secs.clamp(MIN_COMMAND_TIMEOUT_SECS, MAX_COMMAND_TIMEOUT_SECS) as u64);
            let cap = max_output_bytes.clamp(1024, MAX_OUTPUT_BYTES);
            logger::info(
                "remote_cli",
                &format!("Exec from {from} (elevated={elevated}, cwd={:?}): {}", cwd, truncate_log(&command, 160)),
            );
            ctx.ui.status(format!("AI Agent running command from {from}..."));
            let res = run_command(&command, shell.as_deref(), cwd.as_deref(), timeout, elevated, cap);
            logger::info(
                "remote_cli",
                &format!(
                    "Exec done (req={req}): exit={} duration={}ms err={:?}",
                    res.exit_code, res.duration_ms, res.error
                ),
            );
            RemoteCliMsg::ExecResult {
                req,
                exit_code: res.exit_code,
                stdout: res.stdout,
                stderr: res.stderr,
                truncated: res.truncated,
                duration_ms: res.duration_ms,
                error: res.error,
            }
        }
        RemoteCliMsg::ListDir { req, path } => {
            logger::info("remote_cli", &format!("ListDir from {from}: {path}"));
            match list_dir_entries(&path) {
                Ok(entries) => RemoteCliMsg::ListDirResult { req, path, entries, error: None },
                Err(e) => RemoteCliMsg::ListDirResult { req, path, entries: Vec::new(), error: Some(e) },
            }
        }
        RemoteCliMsg::ReadFile { req, path, max_bytes } => {
            logger::info("remote_cli", &format!("ReadFile from {from}: {path}"));
            let limit = max_bytes.clamp(1024, MAX_FILE_READ_BYTES);
            match read_file_bounded(&path, limit) {
                Ok((content, truncated, size)) => {
                    RemoteCliMsg::ReadFileResult { req, content, truncated, size, error: None }
                }
                Err(e) => RemoteCliMsg::ReadFileResult {
                    req,
                    content: String::new(),
                    truncated: false,
                    size: 0,
                    error: Some(e),
                },
            }
        }
        RemoteCliMsg::WriteFile { req, path, content } => {
            logger::info("remote_cli", &format!("WriteFile from {from}: {path} ({} bytes)", content.len()));
            match write_file_atomic(&path, &content) {
                Ok(bytes_written) => RemoteCliMsg::WriteFileResult { req, bytes_written, error: None },
                Err(e) => RemoteCliMsg::WriteFileResult { req, bytes_written: 0, error: Some(e) },
            }
        }
        RemoteCliMsg::Screenshot { req } => {
            logger::info("remote_cli", &format!("Screenshot from {from}"));
            match capture_screenshot_jpeg(ctx) {
                Ok((width, height, jpeg_base64)) => {
                    RemoteCliMsg::ScreenshotResult { req, width, height, jpeg_base64, error: None }
                }
                Err(e) => RemoteCliMsg::ScreenshotResult {
                    req,
                    width: 0,
                    height: 0,
                    jpeg_base64: String::new(),
                    error: Some(e),
                },
            }
        }
        other => other,
    }
}

fn reject_reply(req: &RemoteCliMsg, msg: String) -> RemoteCliMsg {
    match req {
        RemoteCliMsg::Exec { req, .. } => RemoteCliMsg::ExecResult {
            req: *req,
            exit_code: -1,
            stdout: String::new(),
            stderr: String::new(),
            truncated: false,
            duration_ms: 0,
            error: Some(msg),
        },
        RemoteCliMsg::ListDir { req, path } => {
            RemoteCliMsg::ListDirResult { req: *req, path: path.clone(), entries: Vec::new(), error: Some(msg) }
        }
        RemoteCliMsg::ReadFile { req, .. } => RemoteCliMsg::ReadFileResult {
            req: *req,
            content: String::new(),
            truncated: false,
            size: 0,
            error: Some(msg),
        },
        RemoteCliMsg::WriteFile { req, .. } => {
            RemoteCliMsg::WriteFileResult { req: *req, bytes_written: 0, error: Some(msg) }
        }
        RemoteCliMsg::Screenshot { req } => RemoteCliMsg::ScreenshotResult {
            req: *req,
            width: 0,
            height: 0,
            jpeg_base64: String::new(),
            error: Some(msg),
        },
        other => other.clone(),
    }
}

struct CmdOutput {
    exit_code: i32,
    stdout: String,
    stderr: String,
    truncated: bool,
    duration_ms: u64,
    error: Option<String>,
}

fn run_command(
    command: &str,
    shell: Option<&str>,
    cwd: Option<&str>,
    timeout: Duration,
    elevated: bool,
    max_output: usize,
) -> CmdOutput {
    let exec = || run_command_inner(command, shell, cwd, timeout, max_output);
    if elevated {
        exec()
    } else {
        match user_scope::as_user(exec) {
            Ok(out) => out,
            Err(e) => CmdOutput {
                exit_code: -1,
                stdout: String::new(),
                stderr: String::new(),
                truncated: false,
                duration_ms: 0,
                error: Some(format!("Could not run in user context: {e}")),
            },
        }
    }
}

fn run_command_inner(
    command: &str,
    shell: Option<&str>,
    cwd: Option<&str>,
    timeout: Duration,
    max_output: usize,
) -> CmdOutput {
    let started = Instant::now();
    let mut cmd = build_shell_command(command, shell);
    if let Some(dir) = cwd.filter(|d| !d.trim().is_empty()) {
        cmd.current_dir(dir);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return CmdOutput {
                exit_code: -1,
                stdout: String::new(),
                stderr: String::new(),
                truncated: false,
                duration_ms: started.elapsed().as_millis() as u64,
                error: Some(format!("Failed to start shell: {e}")),
            };
        }
    };

    let pid = child.id();
    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let cap = max_output;
    let t_out = std::thread::spawn(move || read_pipe_capped(stdout_pipe, cap));
    let t_err = std::thread::spawn(move || read_pipe_capped(stderr_pipe, cap));

    let mut timed_out = false;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break Some(st),
            Ok(None) => {
                if started.elapsed() >= timeout {
                    timed_out = true;
                    kill_tree(pid, &mut child);
                    break child.wait().ok();
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => break None,
        }
    };

    let (stdout, out_trunc) = t_out.join().unwrap_or_default();
    let (stderr, err_trunc) = t_err.join().unwrap_or_default();
    let exit_code = status.and_then(|s| s.code()).unwrap_or(-1);
    let error = if timed_out { Some(format!("Command timed out after {} s.", timeout.as_secs())) } else { None };
    CmdOutput {
        exit_code,
        stdout,
        stderr,
        truncated: out_trunc || err_trunc,
        duration_ms: started.elapsed().as_millis() as u64,
        error,
    }
}

#[cfg(windows)]
fn build_shell_command(command: &str, shell: Option<&str>) -> Command {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut c = match shell.unwrap_or("powershell").to_ascii_lowercase().as_str() {
        "cmd" => {
            let mut c = Command::new("cmd.exe");
            c.args(["/C", command]);
            c
        }
        "pwsh" => {
            let mut c = Command::new("pwsh.exe");
            c.args(["-NoProfile", "-NonInteractive", "-Command", command]);
            c
        }
        _ => {
            let mut c = Command::new("powershell.exe");
            c.args(["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", command]);
            c
        }
    };
    c.creation_flags(CREATE_NO_WINDOW);
    c
}

#[cfg(not(windows))]
fn build_shell_command(command: &str, shell: Option<&str>) -> Command {
    let bin = match shell.unwrap_or("sh") {
        "bash" => "bash",
        "zsh" => "zsh",
        _ => "sh",
    };
    let mut c = Command::new(bin);
    c.args(["-c", command]);
    c
}

fn kill_tree(pid: u32, child: &mut std::process::Child) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("taskkill.exe")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    let _ = pid;
    let _ = child.kill();
}

fn read_pipe_capped<R: Read>(pipe: Option<R>, max_bytes: usize) -> (String, bool) {
    let Some(mut r) = pipe else { return (String::new(), false) };
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    let mut truncated = false;
    while let Ok(n) = r.read(&mut buf) {
        if n == 0 {
            break;
        }
        if out.len() < max_bytes {
            let keep = (max_bytes - out.len()).min(n);
            out.extend_from_slice(&buf[..keep]);
            if keep < n {
                truncated = true;
            }
        } else {
            truncated = true;
        }
    }
    (String::from_utf8_lossy(&out).into_owned(), truncated)
}

fn list_dir_entries(path: &str) -> Result<Vec<CliDirEntry>, String> {
    let target = if path.trim().is_empty() {
        #[cfg(windows)]
        {
            "C:\\"
        }
        #[cfg(not(windows))]
        {
            "/"
        }
    } else {
        path
    };
    let rd = fs::read_dir(target).map_err(|e| format!("Cannot read directory '{target}': {e}"))?;
    let mut entries = Vec::new();
    for item in rd.flatten().take(500) {
        let p = item.path();
        let meta = item.metadata().ok();
        entries.push(CliDirEntry {
            name: item.file_name().to_string_lossy().into_owned(),
            path: p.to_string_lossy().into_owned(),
            dir: meta.as_ref().is_some_and(|m| m.is_dir()),
            size: meta.as_ref().map_or(0, |m| m.len()),
        });
    }
    entries.sort_by(|a, b| b.dir.cmp(&a.dir).then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase())));
    Ok(entries)
}

fn read_file_bounded(path: &str, limit: usize) -> Result<(String, bool, u64), String> {
    let mut file = fs::File::open(path).map_err(|e| format!("Cannot open '{path}': {e}"))?;
    let size = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut buf = vec![0u8; limit.min(size as usize) + 1];
    let n = file.read(&mut buf).map_err(|e| format!("Cannot read '{path}': {e}"))?;
    let truncated = n > limit || size > limit as u64;
    let slice = &buf[..n.min(limit)];
    Ok((String::from_utf8_lossy(slice).into_owned(), truncated, size))
}

fn write_file_atomic(path: &str, content: &str) -> Result<usize, String> {
    let p = Path::new(path);
    if let Some(parent) = p.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("Cannot create parent directory: {e}"))?;
    }
    storage::write_atomic(p, content.as_bytes()).map_err(|e| format!("Cannot write '{path}': {e}"))?;
    Ok(content.len())
}

fn capture_screenshot_jpeg(ctx: &AppContext) -> Result<(u32, u32, String), String> {
    core_engine::desktop::switch_to_input_desktop();
    let monitors = enumerate_monitors();
    let idx = ctx.host.monitor_index.load(Ordering::Relaxed) % monitors.len().max(1);
    let bounds = *monitors.get(idx).ok_or_else(|| "No monitor available.".to_string())?;
    let mut cap = DesktopCapturer::new_for_monitor(bounds, 1920);
    cap.grab(50);
    let (w, h) = (cap.width(), cap.height());
    let jpeg = JpegEncoder::new(82);
    let bytes = jpeg
        .encode_bgra(cap.pixels(), w, h, w as usize)
        .ok_or_else(|| "JPEG screenshot encoding failed.".to_string())?;
    Ok((w as u32, h as u32, to_base64(&bytes)))
}

fn truncate_log(s: &str, max: usize) -> String {
    if s.len() <= max {
        s.to_string()
    } else {
        let mut end = max;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &s[..end])
    }
}

#[cfg(test)]
mod tests {
    use super::truncate_log;

    #[test]
    fn truncate_log_respects_utf8_boundaries() {
        assert_eq!(truncate_log("short", 10), "short");
        assert_eq!(truncate_log("abcdef", 4), "abcd...");
        // "é" is 2 bytes (indices 3..5); cutting at byte 4 must back off to byte 3 without panicking.
        assert_eq!(truncate_log("abcédef", 4), "abc...");
        // 4-byte emoji at indices 2..6; cutting inside it must back off to index 2.
        assert_eq!(truncate_log("hi🚀there", 4), "hi...");
    }
}
