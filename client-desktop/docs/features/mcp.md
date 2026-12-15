# AI Agents (MCP)

Code: `src/domain/mcp.rs`, `src/infra/mcp_ipc.rs`, `src/infra/mcp_clients.rs`, `src/service/mcp.rs`,
`src/service/remote_cli.rs`, `src/cli.rs`, `ui/views/settings/mcp_pane.slint`, `ui/dialogs/mcp_permission_dialog.slint`.

## Overview

Every desktop edition ships a built-in Model Context Protocol (MCP) bridge so local AI agents (Antigravity,
Claude Code, Cursor, or others) can inspect and operate remote OpenDesk hosts without embedding AI control into
the relay server. All remote traffic travels through the existing `Noise_XX` end-to-end encrypted session
(direct file channel, P2P bulk stream, or E2E-sealed relay fallback via `MSG_REMOTE_CLI = 4` / `remote-cli`).

Remote hosts (including the Headless edition) do not need any AI agent installed or configured: permission checks
live on the controlling (viewer) device, while the remote host only enforces `host_accept_remote_cli` and
`host_allow_elevated` (both enabled by default) for its active viewer.

## Local bridge (`opendesk mcp`) and auto-registration

1. On desktop startup (and during Windows Setup), OpenDesk automatically registers `mcpServers.opendesk` in any
   detected local AI agent config (`~/.gemini/config/mcp_config.json`, `~/.gemini/antigravity-ide/mcp_config.json`,
   `~/.cursor/mcp.json`, `~/.claude.json`, and Claude Desktop), stripping UTF-8 BOMs and preserving existing entries.
   You can also trigger this manually anytime via `opendesk mcp install`.
2. While OpenDesk is running with MCP enabled, `infra::mcp_ipc` binds strictly to `127.0.0.1:0` and writes
   `{port, token, pid}` atomically (`0600` on Unix) to `mcp.ipc` inside the user's private config directory.
3. An AI agent launches `opendesk mcp` over stdio. The shim reads `mcp.ipc`, authenticates using the 256-bit
   bearer token (constant-time comparison), and proxies newline-delimited JSON-RPC 2.0 frames.
4. The agent discovers tools automatically through MCP `initialize` and `tools/list`.

## Exposed MCP tools

| Tool | Capability | Purpose |
| --- | --- | --- |
| `list_hosts` | — | List known and connected remote devices with current MCP policies |
| `exec_command` | `cli_exec` (+ `cli_elevated` if elevated) | Run non-interactive PowerShell/CMD/sh/bash commands with timeout and output cap |
| `list_dir` | `file_read` | List files and directories on the target host |
| `read_file` | `file_read` | Read UTF-8 text files (up to 512 KiB) |
| `write_file` | `file_write` | Atomically write UTF-8 files |
| `screenshot` | `screenshot` | Capture a JPEG screenshot of the remote display |

## Permissions, CLI, and `mcp.json`

Permissions are stored in `mcp.json` alongside `config.json` (reloaded automatically within ~1.4 s when edited
from the CLI) and can be managed in **Settings › AI Agents (MCP)** or from any terminal (GUI and Headless):

- Default viewer policy is **Always Allow** (`always_allow`) with all capabilities enabled so MCP works out of the
  box without manual JSON editing.
- **Deny / Ask / Allow Once / Allow This Session / Always Allow** per remote Desk ID.
- **Always Allow** pins the host's E2E public-key fingerprint (`pinned_key`) when saved per peer and drops back to
  `ask` if the host key changes.
- CLI management (works on both GUI and Headless):
  - `opendesk mcp status` — inspect current bridge, host remote-CLI, default policy, and peer overrides.
  - `opendesk mcp policy <always|ask|deny>` — change default viewer policy.
  - `opendesk mcp peer <desk-id> <always|ask|deny|remove>` — override or clear a device rule.
  - `opendesk mcp host <on|off> [--elevated on|off]` — allow or block incoming remote CLI on this PC.
  - `opendesk mcp enable` / `opendesk mcp disable` — toggle the local MCP IPC bridge.
  - `opendesk mcp install` — register `opendesk mcp` in detected local AI agent configs.
