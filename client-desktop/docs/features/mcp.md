# AI Agents (MCP)

Code: `src/domain/mcp.rs`, `src/infra/mcp_ipc.rs`, `src/service/mcp.rs`, `src/service/remote_cli.rs`,
`ui/views/settings/mcp_pane.slint`, `ui/dialogs/mcp_permission_dialog.slint`.

## Overview

Every desktop edition ships a built-in Model Context Protocol (MCP) bridge so local AI agents (Antigravity,
Claude Code, Cursor, or others) can inspect and operate remote OpenDesk hosts without embedding AI control into
the relay server. All remote traffic travels through the existing `Noise_XX` end-to-end encrypted session
(direct file channel, P2P bulk stream, or E2E-sealed relay fallback via `MSG_REMOTE_CLI = 4` / `remote-cli`).

## Local bridge (`opendesk mcp`)

1. While OpenDesk is running with MCP enabled, `infra::mcp_ipc` binds strictly to `127.0.0.1:0` and writes
   `{port, token, pid}` atomically (`0600` on Unix) to `mcp.ipc` inside the user's private config directory.
2. An AI agent launches `opendesk mcp` over stdio. The shim reads `mcp.ipc`, authenticates using the 256-bit
   bearer token (constant-time comparison), and proxies newline-delimited JSON-RPC 2.0 frames.
3. The agent discovers tools automatically through MCP `initialize` and `tools/list`.

## Exposed MCP tools

| Tool | Capability | Purpose |
| --- | --- | --- |
| `list_hosts` | — | List known and connected remote devices with current MCP policies |
| `exec_command` | `cli_exec` (+ `cli_elevated` if elevated) | Run non-interactive PowerShell/CMD/sh/bash commands with timeout and output cap |
| `list_dir` | `file_read` | List files and directories on the target host |
| `read_file` | `file_read` | Read UTF-8 text files (up to 512 KiB) |
| `write_file` | `file_write` | Atomically write UTF-8 files |
| `screenshot` | `screenshot` | Capture a JPEG screenshot of the remote display |

## Permissions and `mcp.json`

Permissions are stored in `mcp.json` alongside `config.json` and managed in **Settings › AI Agents (MCP)** via
both GUI controls and a validated Raw JSON editor (with an in-app **Docs** reference):

- **Deny / Ask / Allow Once / Allow This Session / Always Allow** per remote Desk ID.
- **Allow This Session** grants live in memory only and are cleared when the remote session closes (or revoked in
  Settings).
- **Always Allow** pins the host's E2E public-key fingerprint (`pinned_key`) and resets to `ask` if the host key
  changes.
- On the host side, `host_accept_remote_cli` and `host_allow_elevated` gate execution and Administrator
  elevation independently; every command is logged to the local trace log.
