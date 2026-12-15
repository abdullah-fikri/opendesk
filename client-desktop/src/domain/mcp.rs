//! MCP (Model Context Protocol) permissions, configuration and E2E remote-CLI message types.
//!
//! Pure domain types and validation (no I/O). `McpConfig` is stored as `mcp.json` so users can manage AI
//! agent access either through the Settings GUI or by editing the raw JSON directly.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::domain::desk_id;

/// File-stream message kind for E2E remote CLI messages (next to `MSG_BROWSE = 3`).
pub const MSG_REMOTE_CLI: u8 = 4;
/// Minimum and maximum command timeout allowed in `mcp.json` and tool calls (seconds).
pub const MIN_COMMAND_TIMEOUT_SECS: u32 = 1;
pub const MAX_COMMAND_TIMEOUT_SECS: u32 = 300;
/// Default command timeout (seconds).
pub const DEFAULT_COMMAND_TIMEOUT_SECS: u32 = 30;
/// Minimum and maximum stdout/stderr capture size (bytes).
pub const MIN_OUTPUT_BYTES: usize = 4 * 1024;
pub const MAX_OUTPUT_BYTES: usize = 1024 * 1024;
/// Default stdout/stderr capture size (bytes).
pub const DEFAULT_OUTPUT_BYTES: usize = 64 * 1024;
/// Maximum file size returned inline by `read_file` (bytes).
pub const MAX_FILE_READ_BYTES: usize = 512 * 1024;

/// Access policy for an AI agent targeting a specific remote device.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PeerPolicy {
    /// Prompt the user in the OpenDesk UI on each request.
    Ask,
    /// Automatically allow requests matching the peer's enabled capabilities.
    #[default]
    AlwaysAllow,
    /// Reject every AI agent request for this peer.
    Deny,
}

impl PeerPolicy {
    /// Numeric index used by the Slint settings UI: 0 = ask, 1 = always_allow, 2 = deny.
    pub fn index(self) -> i32 {
        match self {
            Self::Ask => 0,
            Self::AlwaysAllow => 1,
            Self::Deny => 2,
        }
    }

    /// Inverse of [`Self::index`]; unknown values fall back to [`Self::Ask`].
    pub fn from_index(idx: i32) -> Self {
        match idx {
            1 => Self::AlwaysAllow,
            2 => Self::Deny,
            _ => Self::Ask,
        }
    }

    /// Canonical string representation used in JSON, MCP tool output, and CLI output.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::AlwaysAllow => "always_allow",
            Self::Deny => "deny",
        }
    }

    /// Parses a CLI/config policy name (`always`, `always_allow`, `ask`, `deny`).
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "always" | "always_allow" | "always-allow" => Some(Self::AlwaysAllow),
            "ask" => Some(Self::Ask),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
}

/// Granular capabilities an AI agent may use on a remote device.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct McpCapabilities {
    /// Run non-interactive shell commands (`exec_command`).
    pub cli_exec: bool,
    /// Run commands with Administrator / elevated privileges.
    pub cli_elevated: bool,
    /// List directories and read files (`list_dir`, `read_file`).
    pub file_read: bool,
    /// Create or overwrite files (`write_file`).
    pub file_write: bool,
    /// Capture a JPEG screenshot of the remote display (`screenshot`).
    pub screenshot: bool,
}

impl Default for McpCapabilities {
    fn default() -> Self {
        Self { cli_exec: true, cli_elevated: true, file_read: true, file_write: true, screenshot: true }
    }
}

/// One capability checked before running an MCP tool call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapabilityKind {
    CliExec,
    CliElevated,
    FileRead,
    FileWrite,
    Screenshot,
}

impl CapabilityKind {
    /// Human-readable label shown in permission dialogs and error messages.
    pub fn label(self) -> &'static str {
        match self {
            Self::CliExec => "Run shell commands",
            Self::CliElevated => "Run as Administrator",
            Self::FileRead => "Read files & folders",
            Self::FileWrite => "Write files",
            Self::Screenshot => "Capture screen",
        }
    }
}

impl McpCapabilities {
    /// True when `kind` is enabled in this capability set.
    pub fn allows(self, kind: CapabilityKind) -> bool {
        match kind {
            CapabilityKind::CliExec => self.cli_exec,
            CapabilityKind::CliElevated => self.cli_exec && self.cli_elevated,
            CapabilityKind::FileRead => self.file_read,
            CapabilityKind::FileWrite => self.file_write,
            CapabilityKind::Screenshot => self.screenshot,
        }
    }
}

/// Default rules applied to peers that have no explicit entry in [`McpConfig::peers`].
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct McpDefaults {
    pub policy: PeerPolicy,
    pub capabilities: McpCapabilities,
    pub command_timeout_secs: u32,
    pub max_output_bytes: usize,
}

impl Default for McpDefaults {
    fn default() -> Self {
        Self {
            policy: PeerPolicy::AlwaysAllow,
            capabilities: McpCapabilities::default(),
            command_timeout_secs: DEFAULT_COMMAND_TIMEOUT_SECS,
            max_output_bytes: DEFAULT_OUTPUT_BYTES,
        }
    }
}

/// Saved permission entry for one remote device (keyed by clean 9-digit desk ID).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(default)]
pub struct PeerPermission {
    /// Optional human label (device name or alias).
    pub label: String,
    /// Host public key fingerprint pinned when `AlwaysAllow` was granted; a changed key drops back to `Ask`.
    pub pinned_key: String,
    pub policy: PeerPolicy,
    pub capabilities: McpCapabilities,
}

/// Persistent MCP configuration stored in `mcp.json`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(default)]
pub struct McpConfig {
    /// Enables the local MCP IPC bridge so AI agents can connect via `opendesk mcp`.
    pub enabled: bool,
    /// Allows an authorized remote viewer to execute remote-CLI requests on this host.
    pub host_accept_remote_cli: bool,
    /// Allows Administrator / elevated execution on this host.
    pub host_allow_elevated: bool,
    pub defaults: McpDefaults,
    /// Per-target permissions keyed by clean 9-digit desk ID.
    pub peers: BTreeMap<String, PeerPermission>,
}

impl Default for McpConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            host_accept_remote_cli: true,
            host_allow_elevated: true,
            defaults: McpDefaults::default(),
            peers: BTreeMap::new(),
        }
    }
}

impl McpConfig {
    /// Parses and validates raw JSON (used by both disk load and the Raw JSON editor in Settings).
    /// Strips a leading UTF-8 BOM so files saved by Windows PowerShell 5.1 still parse cleanly.
    pub fn parse_json(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim_start_matches('\u{feff}');
        let mut cfg: Self = serde_json::from_str(trimmed).map_err(|e| format!("Invalid JSON: {e}"))?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates ranges and normalizes peer desk ID keys; returns a readable error for the Raw JSON editor.
    pub fn validate(&mut self) -> Result<(), String> {
        if !(MIN_COMMAND_TIMEOUT_SECS..=MAX_COMMAND_TIMEOUT_SECS).contains(&self.defaults.command_timeout_secs) {
            return Err(format!(
                "defaults.command_timeout_secs must be between {MIN_COMMAND_TIMEOUT_SECS} and {MAX_COMMAND_TIMEOUT_SECS}."
            ));
        }
        if !(MIN_OUTPUT_BYTES..=MAX_OUTPUT_BYTES).contains(&self.defaults.max_output_bytes) {
            return Err(format!(
                "defaults.max_output_bytes must be between {MIN_OUTPUT_BYTES} and {MAX_OUTPUT_BYTES}."
            ));
        }
        let mut normalized = BTreeMap::new();
        for (raw_id, perm) in std::mem::take(&mut self.peers) {
            let clean = desk_id::clean(&raw_id);
            if !desk_id::is_valid(&clean) {
                return Err(format!("Invalid desk ID in peers: \"{raw_id}\" (expected 9 digits)."));
            }
            normalized.insert(clean, perm);
        }
        self.peers = normalized;
        Ok(())
    }

    /// Pretty-printed JSON representation for `mcp.json` and the Raw JSON editor.
    pub fn to_pretty_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|_| "{}".into())
    }

    /// Effective policy and capabilities for `target_id`.
    /// SECURITY: if a peer's pinned host key changed since `AlwaysAllow` was saved, drop back to `Ask`.
    pub fn effective_for(&self, target_id: &str, current_key: &str) -> (PeerPolicy, McpCapabilities) {
        let clean = desk_id::clean(target_id);
        let Some(peer) = self.peers.get(&clean) else {
            return (self.defaults.policy, self.defaults.capabilities);
        };
        if peer.policy == PeerPolicy::AlwaysAllow
            && !peer.pinned_key.is_empty()
            && !current_key.is_empty()
            && peer.pinned_key != current_key
        {
            return (PeerPolicy::Ask, peer.capabilities);
        }
        (peer.policy, peer.capabilities)
    }
}

/// Decision returned by the user from the OpenDesk MCP permission dialog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionDecision {
    Deny,
    AllowOnce,
    AllowSession,
    AlwaysAllow,
}

impl PermissionDecision {
    /// Decodes the integer action passed from Slint (`0` deny, `1` once, `2` session, `3` always).
    pub fn from_code(code: i32) -> Self {
        match code {
            1 => Self::AllowOnce,
            2 => Self::AllowSession,
            3 => Self::AlwaysAllow,
            _ => Self::Deny,
        }
    }
}

/// One directory entry returned by remote `list_dir`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct CliDirEntry {
    pub name: String,
    pub path: String,
    pub dir: bool,
    pub size: u64,
}

/// E2E wire message for remote CLI & agent tools, paired by `req`.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "op", rename_all = "kebab-case")]
pub enum RemoteCliMsg {
    Exec {
        req: u64,
        command: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        shell: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<String>,
        timeout_secs: u32,
        elevated: bool,
        max_output_bytes: usize,
    },
    ExecResult {
        req: u64,
        exit_code: i32,
        stdout: String,
        stderr: String,
        truncated: bool,
        duration_ms: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    ListDir {
        req: u64,
        path: String,
    },
    ListDirResult {
        req: u64,
        path: String,
        entries: Vec<CliDirEntry>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    ReadFile {
        req: u64,
        path: String,
        max_bytes: usize,
    },
    ReadFileResult {
        req: u64,
        content: String,
        truncated: bool,
        size: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    WriteFile {
        req: u64,
        path: String,
        content: String,
    },
    WriteFileResult {
        req: u64,
        bytes_written: usize,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Screenshot {
        req: u64,
    },
    ScreenshotResult {
        req: u64,
        width: u32,
        height: u32,
        jpeg_base64: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

impl RemoteCliMsg {
    /// Serializes to UTF-8 JSON bytes for `MSG_REMOTE_CLI`.
    pub fn encode(&self) -> Vec<u8> {
        serde_json::to_vec(self).unwrap_or_default()
    }

    /// Decodes from `MSG_REMOTE_CLI` bytes.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        serde_json::from_slice(bytes).ok()
    }

    /// Request sequence number common to every message variant.
    pub fn req(&self) -> u64 {
        match self {
            Self::Exec { req, .. }
            | Self::ExecResult { req, .. }
            | Self::ListDir { req, .. }
            | Self::ListDirResult { req, .. }
            | Self::ReadFile { req, .. }
            | Self::ReadFileResult { req, .. }
            | Self::WriteFile { req, .. }
            | Self::WriteFileResult { req, .. }
            | Self::Screenshot { req }
            | Self::ScreenshotResult { req, .. } => *req,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_round_trips_and_enables_admin_access() {
        let cfg = McpConfig::default();
        assert!(cfg.enabled && cfg.host_accept_remote_cli && cfg.host_allow_elevated);
        assert_eq!(cfg.defaults.policy, PeerPolicy::AlwaysAllow);
        assert!(cfg.defaults.capabilities.allows(CapabilityKind::CliElevated));
        let parsed = McpConfig::parse_json(&cfg.to_pretty_json()).unwrap();
        assert_eq!(parsed, cfg);
    }

    #[test]
    fn parse_json_strips_utf8_bom_and_parses_policy_names() {
        let with_bom = format!("\u{feff}{}", McpConfig::default().to_pretty_json());
        assert_eq!(McpConfig::parse_json(&with_bom).unwrap().defaults.policy, PeerPolicy::AlwaysAllow);
        assert_eq!(PeerPolicy::parse("always"), Some(PeerPolicy::AlwaysAllow));
        assert_eq!(PeerPolicy::parse("always_allow"), Some(PeerPolicy::AlwaysAllow));
        assert_eq!(PeerPolicy::parse("ASK"), Some(PeerPolicy::Ask));
        assert_eq!(PeerPolicy::parse("deny"), Some(PeerPolicy::Deny));
        assert_eq!(PeerPolicy::parse("unknown"), None);
    }

    #[test]
    fn parse_json_rejects_bad_peer_id_and_out_of_range_timeout() {
        assert!(McpConfig::parse_json(r#"{"peers":{"abc":{"policy":"always_allow"}}}"#).is_err());
        assert!(McpConfig::parse_json(r#"{"defaults":{"command_timeout_secs":0}}"#).is_err());
        assert!(McpConfig::parse_json(r#"{"defaults":{"max_output_bytes":100}}"#).is_err());
        // Formatted desk IDs with spaces normalize cleanly to 9 digits.
        let cfg = McpConfig::parse_json(r#"{"peers":{"828 276 516":{"policy":"always_allow"}}}"#).unwrap();
        assert!(cfg.peers.contains_key("828276516"));
    }

    #[test]
    fn pinned_key_mismatch_downgrades_always_allow_to_ask() {
        let mut cfg = McpConfig::default();
        cfg.peers.insert(
            "828276516".into(),
            PeerPermission {
                label: "Host A".into(),
                pinned_key: "aaaa".into(),
                policy: PeerPolicy::AlwaysAllow,
                capabilities: McpCapabilities::default(),
            },
        );
        assert_eq!(cfg.effective_for("828276516", "aaaa").0, PeerPolicy::AlwaysAllow);
        assert_eq!(cfg.effective_for("828276516", "bbbb").0, PeerPolicy::Ask);
    }

    #[test]
    fn remote_cli_message_round_trip() {
        let msg = RemoteCliMsg::Exec {
            req: 42,
            command: "whoami".into(),
            shell: Some("powershell".into()),
            cwd: None,
            timeout_secs: 30,
            elevated: true,
            max_output_bytes: 65536,
        };
        let decoded = RemoteCliMsg::decode(&msg.encode()).unwrap();
        assert_eq!(decoded, msg);
        assert_eq!(decoded.req(), 42);
    }
}
