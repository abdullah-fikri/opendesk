//! Auto-registration of the local `opendesk mcp` server in detected AI agent configuration files.
//!
//! Only updates config locations whose parent directory already exists on the user's machine (never creates
//! directories for uninstalled agents). Strips leading UTF-8 BOMs on read, preserves every other `mcpServers`
//! entry and top-level key, skips corrupt JSON files safely, and writes clean UTF-8 atomically.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::infra::{logger, storage};

/// Outcome of inspecting or updating one AI agent MCP configuration file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InstallStatus {
    /// File was created or updated with the current executable path (or its UTF-8 BOM was removed).
    Updated,
    /// File already pointed to the current executable without a BOM; left untouched.
    AlreadyCurrent,
    /// File existed but contained invalid JSON or a non-object root; left untouched.
    Skipped(String),
}

/// One target config file inspected by [`install_all`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstallReport {
    pub agent: &'static str,
    pub path: PathBuf,
    pub status: InstallStatus,
}

/// Registers `mcpServers.opendesk` in every detected AI agent config on this machine using `exe_path`.
pub fn install_all(exe_path: &str) -> Vec<InstallReport> {
    let targets = detect_targets();
    let mut reports = Vec::with_capacity(targets.len());
    for (agent, path) in targets {
        let status = upsert_config_file(&path, exe_path);
        match &status {
            InstallStatus::Updated => {
                logger::info("mcp", &format!("Registered MCP server in {agent} ({}).", path.display()))
            }
            InstallStatus::Skipped(reason) => {
                logger::warn("mcp", &format!("Skipped MCP registration for {agent} ({}): {reason}", path.display()));
            }
            InstallStatus::AlreadyCurrent => {}
        }
        reports.push(InstallReport { agent, path, status });
    }
    reports
}

/// Registers the currently running OpenDesk executable in all detected AI agent configs.
pub fn install_current_exe() -> Vec<InstallReport> {
    let exe = env::current_exe().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "opendesk".into());
    install_all(&exe)
}

fn user_home() -> Option<PathBuf> {
    #[cfg(windows)]
    let raw = env::var_os("USERPROFILE");
    #[cfg(not(windows))]
    let raw = env::var_os("HOME");

    let path = PathBuf::from(raw?);
    let lower = path.to_string_lossy().to_ascii_lowercase();
    // Never write into the Windows LocalSystem profile if invoked without a session user's environment.
    if lower.contains("systemprofile") || !path.is_dir() {
        return None;
    }
    Some(path)
}

fn detect_targets() -> Vec<(&'static str, PathBuf)> {
    let mut out = Vec::new();
    let Some(home) = user_home() else { return out };

    let candidates: &[(&str, PathBuf, bool)] = &[
        ("Antigravity", home.join(".gemini").join("config").join("mcp_config.json"), false),
        ("Antigravity IDE", home.join(".gemini").join("antigravity-ide").join("mcp_config.json"), false),
        ("Cursor", home.join(".cursor").join("mcp.json"), false),
        // Only touch `~/.claude.json` if Claude Code has already created it.
        ("Claude Code", home.join(".claude.json"), true),
    ];

    for (agent, path, require_file) in candidates {
        let exists = if *require_file { path.is_file() } else { path.parent().is_some_and(Path::is_dir) };
        if exists {
            out.push((*agent, path.clone()));
        }
    }

    #[cfg(windows)]
    if let Some(appdata) = env::var_os("APPDATA") {
        let p = PathBuf::from(appdata).join("Claude").join("claude_desktop_config.json");
        if p.parent().is_some_and(Path::is_dir) {
            out.push(("Claude Desktop", p));
        }
    }
    #[cfg(not(windows))]
    {
        let p = home.join(".config").join("Claude").join("claude_desktop_config.json");
        if p.parent().is_some_and(Path::is_dir) {
            out.push(("Claude Desktop", p));
        }
    }

    out
}

/// Inserts or updates `mcpServers.opendesk` in `path` without touching sibling keys or other servers.
pub fn upsert_config_file(path: &Path, exe_path: &str) -> InstallStatus {
    let desired = json!({
        "command": exe_path,
        "args": ["mcp"]
    });

    let (mut root, had_bom, existed) = match fs::read(path) {
        Ok(bytes) => {
            let has_bom = bytes.starts_with(&[0xEF, 0xBB, 0xBF]);
            let text = match std::str::from_utf8(if has_bom { &bytes[3..] } else { &bytes }) {
                Ok(s) => s,
                Err(e) => return InstallStatus::Skipped(format!("non-UTF-8 file: {e}")),
            };
            let trimmed = text.trim();
            if trimmed.is_empty() {
                (Map::new(), has_bom, true)
            } else {
                match serde_json::from_str::<Value>(trimmed) {
                    Ok(Value::Object(map)) => (map, has_bom, true),
                    Ok(_) => return InstallStatus::Skipped("JSON root is not an object".into()),
                    Err(e) => return InstallStatus::Skipped(format!("invalid JSON: {e}")),
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Map::new(), false, false),
        Err(e) => return InstallStatus::Skipped(format!("cannot read: {e}")),
    };

    let servers_val = root.entry("mcpServers").or_insert_with(|| Value::Object(Map::new()));
    let Some(servers) = servers_val.as_object_mut() else {
        return InstallStatus::Skipped("mcpServers is not an object".into());
    };

    let already_matches = existed && !had_bom && servers.get("opendesk") == Some(&desired);
    if already_matches {
        return InstallStatus::AlreadyCurrent;
    }

    servers.insert("opendesk".into(), desired);
    let Ok(mut rendered) = serde_json::to_string_pretty(&Value::Object(root)) else {
        return InstallStatus::Skipped("could not serialize JSON".into());
    };
    rendered.push('\n');

    match storage::write_atomic(path, rendered.as_bytes()) {
        Ok(()) => InstallStatus::Updated,
        Err(e) => InstallStatus::Skipped(format!("cannot write: {e}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir = env::temp_dir().join(format!("opendesk-mcp-clients-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        dir.join(name)
    }

    #[test]
    fn upsert_strips_bom_preserves_siblings_and_is_idempotent() {
        let path = temp_path("bom.json");
        let raw = "\u{feff}{\n  \"theme\": \"dark\",\n  \"mcpServers\": {\n    \"beacon\": { \"command\": \"beacon\", \"args\": [\"mcp\"] }\n  }\n}\n";
        fs::write(&path, raw.as_bytes()).unwrap();

        assert_eq!(upsert_config_file(&path, r"C:\Program Files\OpenDesk\OpenDesk.exe"), InstallStatus::Updated);
        let bytes = fs::read(&path).unwrap();
        assert!(!bytes.starts_with(&[0xEF, 0xBB, 0xBF]), "BOM must be removed");

        let parsed: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(parsed["theme"], "dark");
        assert_eq!(parsed["mcpServers"]["beacon"]["command"], "beacon");
        assert_eq!(parsed["mcpServers"]["opendesk"]["command"], r"C:\Program Files\OpenDesk\OpenDesk.exe");
        assert_eq!(parsed["mcpServers"]["opendesk"]["args"], json!(["mcp"]));

        // Second run with the same exe path must be a no-op.
        assert_eq!(upsert_config_file(&path, r"C:\Program Files\OpenDesk\OpenDesk.exe"), InstallStatus::AlreadyCurrent);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn upsert_creates_missing_file_and_skips_corrupt_json() {
        let missing = temp_path("new.json");
        let _ = fs::remove_file(&missing);
        assert_eq!(upsert_config_file(&missing, "/usr/bin/opendesk"), InstallStatus::Updated);
        let parsed: Value = serde_json::from_slice(&fs::read(&missing).unwrap()).unwrap();
        assert_eq!(parsed["mcpServers"]["opendesk"]["command"], "/usr/bin/opendesk");
        let _ = fs::remove_file(&missing);

        let broken = temp_path("broken.json");
        fs::write(&broken, b"{ not valid json").unwrap();
        assert!(matches!(upsert_config_file(&broken, "/usr/bin/opendesk"), InstallStatus::Skipped(_)));
        assert_eq!(fs::read(&broken).unwrap(), b"{ not valid json");
        let _ = fs::remove_file(&broken);
    }
}
