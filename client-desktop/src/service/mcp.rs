//! Built-in MCP (Model Context Protocol) server and per-target permission manager.
//!
//! Runs inside the local OpenDesk app for every edition (standard and admin) so AI agents connect via
//! `opendesk mcp` over authenticated loopback IPC (`infra::mcp_ipc`), reuse the app's Noise_XX E2E sessions,
//! and prompt the user directly in the OpenDesk UI before accessing any remote device.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{Value, json};

use crate::domain::desk_id;
use crate::domain::mcp::{
    CapabilityKind, MAX_COMMAND_TIMEOUT_SECS, MAX_FILE_READ_BYTES, MIN_COMMAND_TIMEOUT_SECS, McpCapabilities,
    McpConfig, PeerPermission, PeerPolicy, PermissionDecision, RemoteCliMsg,
};
use crate::infra::{key_pins, logger, mcp_ipc, storage};
use crate::service::context::{AppContext, Ctx};
use crate::service::remote_cli;
use crate::service::ui_port::McpPermissionPrompt;
use crate::service::viewer::controller;

/// Maximum time an MCP tool call waits for the user to answer the OpenDesk permission dialog.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(60);
/// Maximum time `ensure_connected` waits for a files-only session to finish connecting.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);

/// One merged row shown in Settings -> AI Agents (MCP): combines saved `mcp.json` rules and active session grants.
#[derive(Clone, Debug)]
pub struct PeerRow {
    pub desk_id: String,
    pub display_id: String,
    pub label: String,
    pub policy: PeerPolicy,
    /// True when an active in-memory `Allow this session` grant is currently in effect.
    pub session_granted: bool,
    pub capabilities: McpCapabilities,
}

/// Snapshot consumed by the Settings UI (`GUI` and `Raw JSON` modes plus `Docs`).
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub config: McpConfig,
    pub raw_json: String,
    pub peers: Vec<PeerRow>,
    pub exe_path: String,
    pub snippet_json: String,
}

struct PendingPrompt {
    tx: Sender<(PermissionDecision, McpCapabilities)>,
}

struct McpState {
    config: McpConfig,
    /// Active `Allow this session` grants keyed by clean desk ID; cleared when the session ends.
    session_grants: HashMap<String, McpCapabilities>,
    pending_prompts: HashMap<u64, PendingPrompt>,
    server: Option<mcp_ipc::Server>,
}

static STATE: Mutex<Option<McpState>> = Mutex::new(None);
static NEXT_PROMPT_ID: AtomicU64 = AtomicU64::new(1);

fn with_state<R>(f: impl FnOnce(&mut McpState) -> R) -> R {
    let mut guard = STATE.lock();
    let state = guard.get_or_insert_with(|| McpState {
        config: storage::load_mcp_config(),
        session_grants: HashMap::new(),
        pending_prompts: HashMap::new(),
        server: None,
    });
    f(state)
}

/// Initializes MCP state from `mcp.json`, starts the local IPC bridge when enabled, and auto-registers the
/// installed executable in detected local AI agent configs (skipped in `OPENDESK_DEV` instances).
pub fn start(ctx: &Ctx) {
    let enabled = with_state(|s| {
        s.config = storage::load_mcp_config();
        s.config.enabled
    });
    if enabled {
        start_ipc(ctx);
        if !storage::dev_instance() {
            crate::infra::mcp_clients::install_current_exe();
        }
    }
}

fn start_ipc(ctx: &Ctx) {
    let ctx_clone = std::sync::Arc::clone(ctx);
    let handler: mcp_ipc::LineHandler =
        std::sync::Arc::new(move |line, client_name| handle_jsonrpc_line(&ctx_clone, line, client_name));
    match mcp_ipc::start_server(handler) {
        Ok(srv) => with_state(|s| s.server = Some(srv)),
        Err(e) => logger::warn("mcp", &format!("Could not start local MCP IPC bridge: {e}")),
    }
}

fn sync_ipc(ctx: &Ctx) {
    let (want, has) = with_state(|s| (s.config.enabled, s.server.is_some()));
    if want && !has {
        start_ipc(ctx);
    } else if !want && has {
        with_state(|s| s.server = None);
        logger::info("mcp", "Local MCP IPC bridge stopped.");
    }
}

/// Reloads `mcp.json` from disk if it changed (e.g. edited via `opendesk mcp` CLI), syncing the IPC bridge and UI.
pub fn reload_from_disk(ctx: &Ctx) {
    let on_disk = storage::load_mcp_config();
    let changed = with_state(|s| {
        if s.config == on_disk {
            false
        } else {
            s.config = on_disk;
            true
        }
    });
    if changed {
        logger::info("mcp", "Reloaded mcp.json changed on disk.");
        sync_ipc(ctx);
        ctx.ui.mcp_state_changed();
    }
}

/// Clears any `Allow this session` grant for `id` when its viewer session ends.
pub fn on_session_closed(ctx: &AppContext, id: &str) {
    let clean = desk_id::clean(id);
    let removed = with_state(|s| s.session_grants.remove(&clean).is_some());
    if removed {
        ctx.ui.mcp_state_changed();
    }
}

/// Returns the current MCP settings, merged peer rows, IPC status and ready-to-copy client snippet.
pub fn snapshot() -> Snapshot {
    let exe_path =
        std::env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "opendesk".into());
    let snippet_json = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "opendesk": {
                "command": exe_path,
                "args": ["mcp"]
            }
        }
    }))
    .unwrap_or_default();

    with_state(|s| {
        let mut merged: BTreeMap<String, PeerRow> = BTreeMap::new();
        for (id, perm) in &s.config.peers {
            let session_caps = s.session_grants.get(id).copied();
            merged.insert(
                id.clone(),
                PeerRow {
                    desk_id: id.clone(),
                    display_id: desk_id::format(id),
                    label: perm.label.clone(),
                    policy: perm.policy,
                    session_granted: session_caps.is_some(),
                    capabilities: session_caps.unwrap_or(perm.capabilities),
                },
            );
        }
        for (id, caps) in &s.session_grants {
            merged.entry(id.clone()).or_insert_with(|| PeerRow {
                desk_id: id.clone(),
                display_id: desk_id::format(id),
                label: history_label(id),
                policy: s.config.defaults.policy,
                session_granted: true,
                capabilities: *caps,
            });
        }
        Snapshot {
            raw_json: s.config.to_pretty_json(),
            config: s.config.clone(),
            peers: merged.into_values().collect(),
            exe_path,
            snippet_json,
        }
    })
}

/// Updates global MCP switches and saves `mcp.json`.
pub fn set_globals(ctx: &Ctx, enabled: bool, host_accept: bool, host_elevated: bool, default_policy: i32) {
    let res = with_state(|s| {
        s.config.enabled = enabled;
        s.config.host_accept_remote_cli = host_accept;
        s.config.host_allow_elevated = host_elevated;
        s.config.defaults.policy = PeerPolicy::from_index(default_policy);
        storage::save_mcp_config(&s.config)
    });
    if let Err(e) = res {
        logger::warn("mcp", &e);
    }
    sync_ipc(ctx);
    ctx.ui.mcp_state_changed();
}

/// Updates default capabilities in `mcp.json`.
pub fn set_default_capabilities(ctx: &Ctx, caps: McpCapabilities) {
    let res = with_state(|s| {
        s.config.defaults.capabilities = caps;
        storage::save_mcp_config(&s.config)
    });
    if let Err(e) = res {
        logger::warn("mcp", &e);
    }
    ctx.ui.mcp_state_changed();
}

/// Adds or updates a manual per-device permission entry in `mcp.json`.
pub fn upsert_peer(
    ctx: &Ctx,
    raw_id: &str,
    label: String,
    policy_idx: i32,
    caps: McpCapabilities,
) -> Result<(), String> {
    let clean = desk_id::clean(raw_id);
    if !desk_id::is_valid(&clean) {
        return Err("Enter a valid 9-digit Desk ID.".into());
    }
    let policy = PeerPolicy::from_index(policy_idx);
    let pinned_key = pinned_fingerprint(&clean);
    with_state(|s| {
        let entry = s.config.peers.entry(clean.clone()).or_default();
        if !label.trim().is_empty() {
            entry.label = label.trim().to_string();
        } else if entry.label.is_empty() {
            entry.label = history_label(&clean);
        }
        entry.policy = policy;
        entry.capabilities = caps;
        if policy == PeerPolicy::AlwaysAllow && !pinned_key.is_empty() {
            entry.pinned_key = pinned_key;
        }
        if policy == PeerPolicy::Deny {
            s.session_grants.remove(&clean);
        } else if let Some(active) = s.session_grants.get_mut(&clean) {
            *active = caps;
        }
        storage::save_mcp_config(&s.config)
    })?;
    ctx.ui.mcp_state_changed();
    Ok(())
}

/// Removes a device's saved permission entry and any active session grant.
pub fn remove_peer(ctx: &Ctx, raw_id: &str) {
    let clean = desk_id::clean(raw_id);
    let _ = with_state(|s| {
        s.config.peers.remove(&clean);
        s.session_grants.remove(&clean);
        storage::save_mcp_config(&s.config)
    });
    ctx.ui.mcp_state_changed();
}

/// Revokes an active `Allow this session` grant for `raw_id` without touching saved `mcp.json` rules.
pub fn revoke_session(ctx: &Ctx, raw_id: &str) {
    let clean = desk_id::clean(raw_id);
    with_state(|s| {
        s.session_grants.remove(&clean);
    });
    ctx.ui.mcp_state_changed();
}

/// Validates and saves raw JSON edited in Settings -> AI Agents (MCP) -> Raw JSON.
pub fn save_raw_json(ctx: &Ctx, raw: &str) -> Result<(), String> {
    let parsed = McpConfig::parse_json(raw)?;
    storage::save_mcp_config(&parsed)?;
    with_state(|s| {
        s.config = parsed;
    });
    sync_ipc(ctx);
    ctx.ui.mcp_state_changed();
    Ok(())
}

/// Completes a pending interactive UI permission prompt.
pub fn resolve_permission(request_id: u64, decision_code: i32, caps: McpCapabilities) {
    let decision = PermissionDecision::from_code(decision_code);
    let pending = with_state(|s| s.pending_prompts.remove(&request_id));
    if let Some(p) = pending {
        let _ = p.tx.send((decision, caps));
    }
}

// ---- MCP JSON-RPC 2.0 protocol ----

fn handle_jsonrpc_line(ctx: &Ctx, line: &str, client_name: &mut String) -> Option<String> {
    let msg: Value = match serde_json::from_str(line) {
        Ok(v) => v,
        Err(e) => return Some(jsonrpc_err(Value::Null, -32700, format!("Parse error: {e}"))),
    };
    let id = msg.get("id").cloned();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(Value::Null);

    // Notifications (no id) must not receive a JSON-RPC reply.
    let is_notification = id.is_none();
    let reply_id = id.unwrap_or(Value::Null);

    match method {
        "initialize" => {
            if let Some(name) = params.pointer("/clientInfo/name").and_then(Value::as_str)
                && !name.trim().is_empty()
            {
                *client_name = name.trim().to_string();
            }
            Some(jsonrpc_ok(
                reply_id,
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": { "tools": {} },
                    "serverInfo": {
                        "name": "opendesk",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ))
        }
        "notifications/initialized" | "notifications/cancelled" => None,
        "ping" if !is_notification => Some(jsonrpc_ok(reply_id, json!({}))),
        "tools/list" if !is_notification => Some(jsonrpc_ok(reply_id, json!({ "tools": tool_definitions() }))),
        "tools/call" if !is_notification => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            Some(match dispatch_tool(ctx, client_name, name, &args) {
                Ok(content) => jsonrpc_ok(reply_id, json!({ "content": content, "isError": false })),
                Err(err) => {
                    jsonrpc_ok(reply_id, json!({ "content": [{ "type": "text", "text": err }], "isError": true }))
                }
            })
        }
        _ if is_notification => None,
        other => Some(jsonrpc_err(reply_id, -32601, format!("Method not found: {other}"))),
    }
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_hosts",
            "description": "List known and currently connected OpenDesk remote devices along with their MCP permission status.",
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "exec_command",
            "description": "Execute a non-interactive shell command on a remote OpenDesk host (runs with Administrator privileges by default).",
            "inputSchema": {
                "type": "object",
                "required": ["host_id", "command"],
                "properties": {
                    "host_id": { "type": "string", "description": "9-digit OpenDesk Desk ID (spaces optional)." },
                    "command": { "type": "string", "description": "Shell command to run." },
                    "shell": { "type": "string", "description": "Optional shell: powershell, pwsh, cmd, bash, sh." },
                    "cwd": { "type": "string", "description": "Optional working directory on the remote host." },
                    "timeout_secs": { "type": "integer", "description": "Command timeout in seconds (1..300)." },
                    "elevated": { "type": "boolean", "description": "Run with Administrator/elevated privileges (default: true)." }
                }
            }
        },
        {
            "name": "list_dir",
            "description": "List files and folders inside a directory on a remote OpenDesk host.",
            "inputSchema": {
                "type": "object",
                "required": ["host_id", "path"],
                "properties": {
                    "host_id": { "type": "string" },
                    "path": { "type": "string" }
                }
            }
        },
        {
            "name": "read_file",
            "description": "Read a text file from a remote OpenDesk host (bounded to 512 KiB).",
            "inputSchema": {
                "type": "object",
                "required": ["host_id", "path"],
                "properties": {
                    "host_id": { "type": "string" },
                    "path": { "type": "string" },
                    "max_bytes": { "type": "integer" }
                }
            }
        },
        {
            "name": "write_file",
            "description": "Atomically write UTF-8 text content to a file on a remote OpenDesk host.",
            "inputSchema": {
                "type": "object",
                "required": ["host_id", "path", "content"],
                "properties": {
                    "host_id": { "type": "string" },
                    "path": { "type": "string" },
                    "content": { "type": "string" }
                }
            }
        },
        {
            "name": "screenshot",
            "description": "Capture a JPEG screenshot of the active monitor on a remote OpenDesk host.",
            "inputSchema": {
                "type": "object",
                "required": ["host_id"],
                "properties": {
                    "host_id": { "type": "string" }
                }
            }
        }
    ])
}

fn dispatch_tool(ctx: &Ctx, client_name: &str, name: &str, args: &Value) -> Result<Value, String> {
    if name == "list_hosts" {
        return Ok(json!([{ "type": "text", "text": list_hosts_json(ctx) }]));
    }
    let raw_id = args.get("host_id").and_then(Value::as_str).ok_or("Missing required argument: host_id")?;
    let host_id = desk_id::clean(raw_id);
    if !desk_id::is_valid(&host_id) {
        return Err(format!("Invalid host_id \"{raw_id}\" (expected 9-digit Desk ID)."));
    }

    match name {
        "exec_command" => {
            let command = args.get("command").and_then(Value::as_str).ok_or("Missing required argument: command")?;
            let shell = args.get("shell").and_then(Value::as_str).map(String::from);
            let cwd = args.get("cwd").and_then(Value::as_str).map(String::from);
            let elevated = args.get("elevated").and_then(Value::as_bool).unwrap_or(true);
            let (def_timeout, max_out) =
                with_state(|s| (s.config.defaults.command_timeout_secs, s.config.defaults.max_output_bytes));
            let timeout_secs = args
                .get("timeout_secs")
                .and_then(Value::as_u64)
                .map(|v| v as u32)
                .unwrap_or(def_timeout)
                .clamp(MIN_COMMAND_TIMEOUT_SECS, MAX_COMMAND_TIMEOUT_SECS);
            let cap = if elevated { CapabilityKind::CliElevated } else { CapabilityKind::CliExec };
            authorize(ctx, client_name, &host_id, name, &format!("Run: {command}"), cap, elevated)?;
            ensure_connected(ctx, &host_id)?;
            let reply = remote_cli::call(
                ctx,
                &host_id,
                RemoteCliMsg::Exec {
                    req: 0,
                    command: command.to_string(),
                    shell,
                    cwd,
                    timeout_secs,
                    elevated,
                    max_output_bytes: max_out,
                },
                Duration::from_secs(u64::from(timeout_secs) + 10),
            )?;
            let RemoteCliMsg::ExecResult { exit_code, stdout, stderr, truncated, duration_ms, error, .. } = reply
            else {
                return Err("Unexpected reply from host.".into());
            };
            if let Some(err) = error {
                return Err(format!("{err}\nstdout:\n{stdout}\nstderr:\n{stderr}"));
            }
            let summary = serde_json::to_string_pretty(&json!({
                "exit_code": exit_code,
                "duration_ms": duration_ms,
                "truncated": truncated,
                "stdout": stdout,
                "stderr": stderr
            }))
            .unwrap_or_default();
            Ok(json!([{ "type": "text", "text": summary }]))
        }
        "list_dir" => {
            let path = args.get("path").and_then(Value::as_str).unwrap_or("");
            authorize(
                ctx,
                client_name,
                &host_id,
                name,
                &format!("List directory: {path}"),
                CapabilityKind::FileRead,
                false,
            )?;
            ensure_connected(ctx, &host_id)?;
            let reply = remote_cli::call(
                ctx,
                &host_id,
                RemoteCliMsg::ListDir { req: 0, path: path.to_string() },
                Duration::from_secs(20),
            )?;
            let RemoteCliMsg::ListDirResult { path, entries, error, .. } = reply else {
                return Err("Unexpected reply from host.".into());
            };
            if let Some(err) = error {
                return Err(err);
            }
            let text = serde_json::to_string_pretty(&json!({ "path": path, "entries": entries })).unwrap_or_default();
            Ok(json!([{ "type": "text", "text": text }]))
        }
        "read_file" => {
            let path = args.get("path").and_then(Value::as_str).ok_or("Missing required argument: path")?;
            let max_bytes = args
                .get("max_bytes")
                .and_then(Value::as_u64)
                .map(|v| v as usize)
                .unwrap_or(MAX_FILE_READ_BYTES)
                .clamp(1024, MAX_FILE_READ_BYTES);
            authorize(
                ctx,
                client_name,
                &host_id,
                name,
                &format!("Read file: {path}"),
                CapabilityKind::FileRead,
                false,
            )?;
            ensure_connected(ctx, &host_id)?;
            let reply = remote_cli::call(
                ctx,
                &host_id,
                RemoteCliMsg::ReadFile { req: 0, path: path.to_string(), max_bytes },
                Duration::from_secs(20),
            )?;
            let RemoteCliMsg::ReadFileResult { content, truncated, size, error, .. } = reply else {
                return Err("Unexpected reply from host.".into());
            };
            if let Some(err) = error {
                return Err(err);
            }
            let text =
                serde_json::to_string_pretty(&json!({ "size": size, "truncated": truncated, "content": content }))
                    .unwrap_or_default();
            Ok(json!([{ "type": "text", "text": text }]))
        }
        "write_file" => {
            let path = args.get("path").and_then(Value::as_str).ok_or("Missing required argument: path")?;
            let content = args.get("content").and_then(Value::as_str).ok_or("Missing required argument: content")?;
            authorize(
                ctx,
                client_name,
                &host_id,
                name,
                &format!("Write file: {path} ({} bytes)", content.len()),
                CapabilityKind::FileWrite,
                false,
            )?;
            ensure_connected(ctx, &host_id)?;
            let reply = remote_cli::call(
                ctx,
                &host_id,
                RemoteCliMsg::WriteFile { req: 0, path: path.to_string(), content: content.to_string() },
                Duration::from_secs(20),
            )?;
            let RemoteCliMsg::WriteFileResult { bytes_written, error, .. } = reply else {
                return Err("Unexpected reply from host.".into());
            };
            if let Some(err) = error {
                return Err(err);
            }
            Ok(json!([{ "type": "text", "text": format!("Wrote {bytes_written} bytes to {path}") }]))
        }
        "screenshot" => {
            authorize(ctx, client_name, &host_id, name, "Capture remote screen", CapabilityKind::Screenshot, false)?;
            ensure_connected(ctx, &host_id)?;
            let reply = remote_cli::call(ctx, &host_id, RemoteCliMsg::Screenshot { req: 0 }, Duration::from_secs(20))?;
            let RemoteCliMsg::ScreenshotResult { width, height, jpeg_base64, error, .. } = reply else {
                return Err("Unexpected reply from host.".into());
            };
            if let Some(err) = error {
                return Err(err);
            }
            Ok(json!([
                { "type": "text", "text": format!("Captured {width}x{height} JPEG screenshot of {host_id}.") },
                { "type": "image", "data": jpeg_base64, "mimeType": "image/jpeg" }
            ]))
        }
        other => Err(format!("Unknown tool: {other}")),
    }
}

fn list_hosts_json(ctx: &AppContext) -> String {
    let active: Vec<String> = ctx.viewers.all().into_iter().map(|s| s.id.clone()).collect();
    let history = storage::load_history();
    let snap = snapshot();
    let default_policy = snap.config.defaults.policy.as_str();
    let perm_label = |p: &PeerRow| if p.session_granted { "allow_this_session" } else { p.policy.as_str() };
    let mut devices: BTreeMap<String, Value> = BTreeMap::new();
    for h in history {
        let clean = desk_id::clean(&h.desk_id);
        let perm = snap.peers.iter().find(|p| p.desk_id == clean);
        devices.insert(
            clean.clone(),
            json!({
                "host_id": clean,
                "display_id": desk_id::format(&clean),
                "label": h.alias,
                "connected": active.contains(&clean),
                "permission": perm.map_or(default_policy, perm_label),
            }),
        );
    }
    for id in &active {
        devices.entry(id.clone()).or_insert_with(|| {
            json!({
                "host_id": id,
                "display_id": desk_id::format(id),
                "label": history_label(id),
                "connected": true,
                "permission": default_policy,
            })
        });
    }
    for p in &snap.peers {
        devices.entry(p.desk_id.clone()).or_insert_with(|| {
            json!({
                "host_id": p.desk_id,
                "display_id": p.display_id,
                "label": p.label,
                "connected": active.contains(&p.desk_id),
                "permission": perm_label(p),
            })
        });
    }
    serde_json::to_string_pretty(&json!({
        "local_desk_id": ctx.local_id,
        "devices": devices.into_values().collect::<Vec<_>>()
    }))
    .unwrap_or_else(|_| "{}".into())
}

fn authorize(
    ctx: &AppContext,
    client_name: &str,
    host_id: &str,
    tool_name: &str,
    action_summary: &str,
    cap: CapabilityKind,
    elevated: bool,
) -> Result<(), String> {
    let current_key = pinned_fingerprint(host_id);
    let (policy, caps, session_caps) = with_state(|s| {
        let (policy, caps) = s.config.effective_for(host_id, &current_key);
        let session_caps = s.session_grants.get(host_id).copied();
        (policy, caps, session_caps)
    });

    if policy == PeerPolicy::Deny {
        return Err(format!("Access to {} is denied in OpenDesk Settings -> AI Agents.", desk_id::format(host_id)));
    }
    if let Some(sc) = session_caps
        && sc.allows(cap)
    {
        return Ok(());
    }
    if policy == PeerPolicy::AlwaysAllow {
        if caps.allows(cap) {
            return Ok(());
        }
        return Err(format!(
            "Capability \"{}\" is disabled for {} in OpenDesk Settings -> AI Agents.",
            cap.label(),
            desk_id::format(host_id)
        ));
    }

    // Prompt the user directly inside the running OpenDesk app.
    let request_id = NEXT_PROMPT_ID.fetch_add(1, Ordering::Relaxed);
    let (tx, rx) = mpsc::channel();
    with_state(|s| {
        s.pending_prompts.insert(request_id, PendingPrompt { tx });
    });
    let label = peer_label(host_id);
    ctx.ui.mcp_permission_request(McpPermissionPrompt {
        request_id,
        client_name: client_name.to_string(),
        target_id: host_id.to_string(),
        target_label: label.clone(),
        tool_name: tool_name.to_string(),
        action_summary: action_summary.to_string(),
        elevated,
        capabilities: caps,
    });

    let (decision, chosen_caps) = match rx.recv_timeout(PROMPT_TIMEOUT) {
        Ok(res) => res,
        Err(_) => {
            with_state(|s| {
                s.pending_prompts.remove(&request_id);
            });
            return Err("Permission request timed out in OpenDesk UI.".into());
        }
    };

    match decision {
        PermissionDecision::Deny => Err("Permission denied by OpenDesk user.".into()),
        PermissionDecision::AllowOnce => {
            if chosen_caps.allows(cap) {
                Ok(())
            } else {
                Err(format!("Capability \"{}\" was not granted.", cap.label()))
            }
        }
        PermissionDecision::AllowSession => {
            with_state(|s| {
                s.session_grants.insert(host_id.to_string(), chosen_caps);
            });
            ctx.ui.mcp_state_changed();
            if chosen_caps.allows(cap) {
                Ok(())
            } else {
                Err(format!("Capability \"{}\" was not granted for this session.", cap.label()))
            }
        }
        PermissionDecision::AlwaysAllow => {
            let _ = with_state(|s| {
                s.config.peers.insert(
                    host_id.to_string(),
                    PeerPermission {
                        label: label.clone(),
                        pinned_key: current_key,
                        policy: PeerPolicy::AlwaysAllow,
                        capabilities: chosen_caps,
                    },
                );
                s.session_grants.remove(host_id);
                storage::save_mcp_config(&s.config)
            });
            ctx.ui.mcp_state_changed();
            if chosen_caps.allows(cap) {
                Ok(())
            } else {
                Err(format!("Capability \"{}\" was not granted in Always Allow.", cap.label()))
            }
        }
    }
}

fn ensure_connected(ctx: &AppContext, host_id: &str) -> Result<(), String> {
    if ctx.viewers.get(host_id).is_some_and(|s| s.is_connected()) {
        return Ok(());
    }
    if !controller::request_files(ctx, host_id) {
        return Err(format!("Could not open a connection to {}.", desk_id::format(host_id)));
    }
    let started = Instant::now();
    while started.elapsed() < CONNECT_TIMEOUT {
        if ctx.viewers.get(host_id).is_some_and(|s| s.is_connected()) {
            return Ok(());
        }
        if ctx.viewers.get(host_id).is_none() {
            return Err(format!("Connection to {} closed before becoming ready.", desk_id::format(host_id)));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("Timed out connecting to {} (device offline or unreachable).", desk_id::format(host_id)))
}

fn pinned_fingerprint(id: &str) -> String {
    key_pins::pinned(id)
        .map(|k| k.iter().take(10).map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(""))
        .unwrap_or_default()
}

fn peer_label(id: &str) -> String {
    let saved = with_state(|s| s.config.peers.get(id).map(|p| p.label.clone()).unwrap_or_default());
    if !saved.is_empty() { saved } else { history_label(id) }
}

fn history_label(id: &str) -> String {
    let clean = desk_id::clean(id);
    storage::load_history()
        .into_iter()
        .find(|h| desk_id::clean(&h.desk_id) == clean)
        .map(|h| h.alias)
        .unwrap_or_default()
}

fn jsonrpc_ok(id: Value, result: Value) -> String {
    serde_json::to_string(&json!({ "jsonrpc": "2.0", "id": id, "result": result })).unwrap_or_default()
}

fn jsonrpc_err(id: Value, code: i32, message: String) -> String {
    serde_json::to_string(&json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } }))
        .unwrap_or_default()
}
