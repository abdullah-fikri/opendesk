# Changelog

All notable changes to OpenDesk. Versions follow [Semantic Versioning](https://semver.org); the single source of
truth is `VERSION`. The release workflow copies the section of the tagged version into the GitHub Release.

## [Unreleased]

## [1.8.1] - 2026-12-15

### Highlights
- Fixed Windows MCP loopback IPC dropping idle connections after 5 seconds and leaving `opendesk mcp` hanging until a 3-minute timeout.
- MCP now defaults to `always_allow` on the viewer side with automatic registration into detected AI agent configs (Antigravity, Cursor, Claude) on install and startup—no manual JSON setup required.
- Added `opendesk mcp` terminal subcommands (`status`, `policy`, `peer`, `host`, `enable`, `disable`, `install`) for both GUI and Headless editions, with live reload of `mcp.json`.

### Added
- Desktop: `opendesk mcp status|policy|peer|host|enable|disable|install` CLI subcommands to inspect and configure MCP permissions from any terminal on both GUI and Headless editions.
- Desktop: automatic MCP server registration (`infra::mcp_clients`) on desktop startup, Windows Setup (`installer/opendesk.iss`), and `opendesk mcp install`, stripping UTF-8 BOMs and preserving sibling `mcpServers` entries.
- Desktop: live reload of `mcp.json` in the background settings watcher so CLI permission edits take effect without restarting OpenDesk.

### Changed
- Desktop: default MCP viewer policy (`defaults.policy`) is now `always_allow` (pinned host-key mismatch still drops back to `ask`).

### Fixed
- Desktop: fixed Windows Winsock `SO_RCVTIMEO` remaining stuck at 5 seconds on the cloned IPC reader socket, which caused idle MCP bridges to silently disconnect, hang for 3 minutes on the next tool call, and exit unexpectedly on the subsequent call.
- Desktop: `opendesk mcp` stdio bridge now exits cleanly instead of staying alive as a zombie when the local IPC connection closes.
- Desktop: fixed `list_hosts` hardcoding `"ask"` instead of reporting `defaults.policy` for peers without explicit overrides.
- Desktop: `McpConfig::parse_json` now strips leading UTF-8 BOM bytes so PowerShell-edited `mcp.json` files parse cleanly.

## [1.8.0] - 2026-12-15

### Highlights
- Built-in local MCP (Model Context Protocol) bridge in every desktop edition so local AI agents (Antigravity, Claude Code, Cursor, or others) can run remote shell, file, and screenshot tools over existing Noise_XX end-to-end encrypted sessions.
- Much faster file transfers over P2P/Double-NAT links by eliminating Windows 15.6 ms timer stalls, relaxing bulk-only LEDBAT congestion targets, and raising P2P in-flight buffers.
- Sharper remote scrolling at dynamic refresh rates (no hardcoded 60 FPS cap) with higher High-preset H.264 quality/bitrate and persistent Native resolution across sessions.

### Added
- Desktop: `opendesk mcp` stdio bridge with authenticated loopback IPC (`mcp.ipc`, 256-bit token) exposing `list_hosts`, `exec_command`, `list_dir`, `read_file`, `write_file`, and `screenshot` over end-to-end encrypted `MSG_REMOTE_CLI` channels (no relay server changes required).
- Desktop: interactive MCP permission dialog (`Deny`, `Allow Once`, `Allow This Session`, `Always Allow` bound to the host's pinned E2E key) with granular capability toggles (`Shell CLI`, `Administrator`, `Read Files`, `Write Files`, `Screenshot`).
- Desktop: Settings › AI Agents (MCP) page in all desktop editions with GUI per-device management, a validated Raw JSON editor for `mcp.json`, and an in-app Docs sub-page with copy-ready setup JSON and configuration reference.
- Desktop: `OPENDESK_FILE_PREFER_LANE=1` environment toggle to prefer the relay file lane over UDP P2P when direct TCP is unavailable.

### Changed
- Desktop: `Performance::High` raises H.264 bitrate scaling (`3.0x`, up to 24 Mbps), encoder quality (`quality_vs_speed = 67`), and dynamic FPS-scaled VBV buffering, while preserving lossless `MoveRect` scrolling whenever newly dirty area and live frame-budget encode time stay low.
- Desktop: selected viewer resolution mode (including Native) is now persisted in `config.json` across restarts.
- Desktop: P2P bulk file transfers request a 1 ms Windows high-resolution timer (`timeBeginPeriod(1)`) while active, use an 80 ms LEDBAT delay target in files-only sessions (25 ms alongside video), raise `MIN_WINDOW` / `INITIAL_WINDOW` / `MIN_RTO`, and expand P2P in-flight buffering to 4 MB.

### Fixed
- Desktop: fixed severe P2P file transfer slowdowns and excessive retransmits on Double-NAT / WAN links during files-only transfers.
- Desktop: fixed brief text/UI blur while scrolling on High quality / Native resolution before idle refine settled.

## [1.7.0] - 2026-12-01

### Highlights
- Drag any remote session tab out into its own window to view multiple computers side by side, and drag it back into the tab bar anytime.
- Refreshed desktop interface with layered glass surfaces, updated cards, and cleaner menus and popovers.
- Choose Light, Dark, or Auto appearance along with one of six accent colors in Settings › Appearance.
- Browse files faster with a sidebar of quick places and drives plus live search inside each folder.

### Added
- Desktop: detached session windows. Right-click a session tab or drag it off the tab strip to open it in its own resizable window; "Back to tabs", closing the window, or dragging it back onto the tab strip re-attaches it without interrupting the session.
- Desktop: Settings › Appearance page with Light, Dark, and Auto previews and a six-color accent picker (`accent_color` in `config.json`).
- Desktop: Finder-style sidebar shortcuts (favorites and drives) and live in-folder search on both panes of the file browser.

### Changed
- Desktop: refreshed Dashboard, File Browser, Settings, Monitor Wall, Transfer Panel, and popup menus with layered glass surfaces; removed the separate frosted appearance option.
- Desktop: updated Slint UI toolkit dependency to 1.19.

### Fixed
- Desktop: fixed Rust clippy warnings on newer stable toolchains (`try_update` and Linux-only unused `mut` / dead constant).

## [1.6.0] - 2026-11-23

### Added
- Desktop: direct file channel. File transfers between two desktops now get a TCP connection of their own,
  end-to-end encrypted with the device keys, instead of crawling behind the video on the P2P path or the relay
  (where they were cut whenever the P2P path dropped and then held at 64 KB/s). Copy-paste, drag and drop and
  "Send files" use it automatically when both sides have this version; the P2P path and the relay remain the
  fallbacks. `OPENDESK_FILE_CHANNEL=0` turns it off.
- Desktop: file browser, opened with **Files** on a device card or row, no remote screen needed. It connects a
  files-only session (no tab, no screen stream, no sound; the host idles its capture) and shows this computer on
  the left and the device on the right: browse folders, select, send and get both ways, create folders. Copies
  run as normal transfers over the direct file channel when it gets through, else the relay, unpaced since no
  video shares the line. Listings reach the device over the relay (sealed end to end) when there is no direct
  path. On the host every file operation runs as the signed-in user, and only the session's viewer can browse.
- Android (admin): the monitor wall is a tab in the bottom bar, runs in landscape and shows at most 2×2 screens;
  device names sit in small glass capsules.
- Android viewer: a radial session menu. Hold the right edge (or slide in from it), slide to an action and lift:
  keyboard, trackpad/touch, display (fit, fill, next monitor), keys (Esc, Tab, Win, Alt+Tab, Task Manager),
  scroll mode and the full controls. A tap on the grip keeps it open for tapping.
- Android viewer: hardware H.264 decoding. Phones with a hardware decoder ask hosts for H.264 during motion
  (scrolling, video, moving windows), decoded by MediaCodec straight to the screen; still screens stay sharp JPEG.
  If the decoder fails, the phone shows a notice and asks for JPEG only from the next connection. Hosts and
  desktop viewers are unchanged.
- Android viewer: "Fill screen" covers the whole phone screen, notch included, with no black bands; the cut-off
  edges are reached by panning, and the cursor pulls the view along. Fit or fill is remembered per orientation
  (landscape fills by default).

### Changed
- Android viewer: motion switches to H.264 at once at the normal bitrate on hosts with this version (`h264-eager`);
  older hosts are asked for the High preset instead. Settings → Remote control → Data saver asks for the Low preset.
- Android glass keyboard: the view glides so the focused field stays above the keyboard (small fields zoom in),
  split layout in landscape, paste from the phone's clipboard, and Auto keyboard / Keyboard choice in Settings.
- Android: iOS-style tab bar: outlined icons that fill and take the accent colour when selected, no pill.
- Android viewer: nothing stays over the remote screen but a faint grip. The session pill (name, FPS, E2E,
  disconnect) slides in on a swipe down from the top and hides itself; the "Controls" button is gone.
- Android viewer: scrolling follows the finger line by line and a flick coasts, instead of a whole wheel notch
  every few pixels. Linux hosts add partial notches up (Windows hosts already pass them through).
- Android: the relay pill on Devices shows only when there is no relay or it is offline; the bottom bar icons are
  centred and sized consistently; the Monitor wall button has its own grid icon.

### Fixed
- Android monitor wall: a 3x3 (or 4x4) grid showed fewer columns on a tall phone; the wall now keeps the chosen
  number of columns.
- Desktop: a device could stay offline for good after its internet went up and down, although OpenDesk was
  still running (only a restart helped). Connecting to the relay had no timeout, so a TLS or WebSocket handshake
  cut off mid-way waited forever. Each attempt now gives up after 20 s and starts over with a fresh DNS lookup
  and socket; a connection the relay does not register within 30 s is redone; and a watchdog restarts the
  service's agent if the connection loop ever stops making progress for 3 minutes.
- Relay: the admin device list takes "online" from the live connections, so a late offline write of a
  dropped connection no longer shows a connected device offline.

## [1.5.0] - 2026-11-19

Minor release: no protocol change. The Android monitor wall works with any relay that runs the desktop wall.

### Added
- Android admin edition (`OpenDesk-Admin-<version>.apk`, application ID `com.opendesk.app.admin`): chosen at
  build time like the desktop's, installable beside the standard app, with its own desk ID.
- Monitor wall on Android (admin edition): live thumbnails of up to 16 computers per page, swipe or automatic page
  turning, full screen, double-tap to connect. View only; nothing streams while the app is in the background.

### Changed
- Desktop: redesigned window with its own title bar, new icons and fonts (Inter, JetBrains Mono); the "System"
  appearance now follows Windows light/dark changes while the app runs.
- Android: redesigned Devices, Sessions and Settings pages for phones and tablets (rail and detail pane on
  tablets), light/dark theme with an appearance setting, new launcher icon, and a long-press menu (Connect, Rename,
  Delete). The admin edition lists devices from the relay's registry with live presence.
- Android: the "Administrator mode" switch in Settings is gone; the edition decides it.
- Release APKs and App Bundles are signed with the project's key (no more `-unsigned` assets).

### Fixed
- Docker deployment: the relay did not start because a CPU reservation conflicted with the CPU limit
  ("Conflicting options: Nano CPUs and CPU Period"); only the memory reservation is kept.

## [1.4.1] - 2026-11-16

Patch release: no protocol change; update both sides of a session.

### Fixed
- Files sent over the direct P2P path (new in 1.4.0) were never confirmed: the relay dropped the receiver's
  confirmation, so each file failed after two minutes with "no confirmation from the receiver" even though it had
  arrived. Pasting a few small files took minutes, and files sent late landed in `Downloads\OpenDesk` instead of
  where they were pasted. The confirmation now goes back over the P2P path.
- The direct TCP path opens on Linux and macOS too (`SO_REUSEPORT` on its sockets).

## [1.4.0] - 2026-11-16

Minor release: every protocol addition below is negotiated per peer, so 1.3.x peers keep working.

### Highlights
- A redesigned interface: softer rounded surfaces, a cleaner home screen, and a Settings page with a sidebar, solid
  coloured icons and the OpenDesk logo. It adapts to small windows.
- Much faster, smoother remote screens: GPU H.264 decoding and encoding without CPU copies, less data per frame,
  and lossless text.
- File transfer reworked: copied files keep their dates and attributes, transfers resume after a dropped
  connection, run over the direct P2P path when there is one, and drop onto the exact spot of the host's screen.
- Better connections between networks: IPv6, router port mapping and a direct TCP path when UDP is blocked.
- Games: relative mouse (pointer lock), horizontal scrolling and the middle/back/forward mouse buttons.

### Changed
- Interface: new theme (rounded corners, layered dark surfaces), plain Relay Hosts / Session History / Monitor
  Wall tabs (a count shows only while a search filters the list), the two home cards sit side by side and stack in
  a narrow window. Settings is a sidebar (Security, Server, Audio, Mouse); in the admin edition the relay address
  and viewing performance moved from the "Server" dialog into Settings › Server. The window can shrink to
  640 × 480 outside viewer sessions (viewer sessions keep their 880 × 560 minimum for the toolbar).
- Pointer lock is off by default.
- A short launch video plays as a start-up splash on every launch from the shortcut or Start menu, also when
  the service already runs the app in the tray; a click or key skips it. Clicking the tray icon does not play it.

### Added
- Settings › Mouse › Pointer lock, and relative mouse for games that capture the mouse (`mouse-relative`).
- Horizontal scrolling (tilt wheel, touchpad); middle, back and forward mouse buttons; held buttons are released
  on disconnect.
- Copied images follow the clipboard (`clipboard-image`).
- Files: send several loose files as one group (`file-group`), keep creation/access times and read-only/hidden/
  archive attributes, resume transfers cut by a lost connection or P2P path (`file-resume`), adaptive deflate
  for binary chunks (`file-deflate`), transfers over the P2P path (`file-p2p`), incoming files shown on the
  host's screen, and files dropped under the dropped point on the host's screen.
- Network: direct TCP path when UDP is dropped, router port mapping and global IPv6 as extra P2P candidates,
  retransmission of lost P2P video fragments on request (`video-nack`), a Wi-Fi media streaming mode.
- Viewer: latency overlay completed; lossless text and UI tiles for viewers that ask for them (`tile-lossless`).
- Relay: logs the UDP socket buffers the kernel granted; derives its GC memory limit from the container limit.

### Performance
- H.264 decoded on the GPU in the viewer; zero-copy hardware H.264 encoding on the host, also when the stream is
  scaled down; only changed screen boxes are read back from the GPU and only changed rows are refilled.
- Remote screens use their own GL textures and upload changed rows only; NV12→RGBA conversion uses AVX2.
- Latency-critical threads join MMCSS; P2P video is paced over half a frame interval and its window follows the
  ack round trip; file transfers are paced by the relay round trip.
- Relay drops WebSocket video deltas that waited too long in a viewer's queue.

### Fixed
- A video frame is never decoded twice after a retransmit.
- Copied files are sent only for a real new copy and never pasted back to their sender; the sent percentage
  follows the bytes the relay has read.
- The clipboard offer survives a new helper process; a Windows service host uses a clipboard helper that runs as
  the session user.

## [1.3.1] - 2026-11-13

### Highlights
- A computer no longer stays "Offline" after its network drops silently: it reconnects by itself within
  45 seconds.

### Fixed
- Relay connection: a socket whose TCP state was dropped on the way (modem or NAT reset, sleep) never reported
  an error, so the client kept showing Online and never reconnected while the relay had already marked the
  device offline. Any frame from the relay (keep-alive pings included) now refreshes a timer; 45 s without one
  (three missed pings, before the relay's own 60 s drop) counts as a lost connection and the client reconnects,
  replacing its old registration so the device stays online.

## [1.3.0] - 2026-11-13

### Highlights
- Find a computer fast: type in the new search box on the Relay Hosts and Session History lists.
- Copying several files to a remote computer now brings all of them, not just one.
- Dragging works on the remote screen: select text in a terminal and resize windows.
- Hear the remote computer's sound during a session, and turn its microphone on or off.
- `opendesk update` now shows each step with a progress bar, and `--now` installs right away.
- The connection holds better: a session survives a network drop of up to 30 seconds, and fast mouse moves on a
  slow network no longer cut it.

### Added
- Dashboard: a search field on the Relay Hosts and Session History lists, rows that can be selected with a click
  or the arrow keys (double-click does not connect), and a wider tab bar.
- Host sound: a Windows host streams its speaker output (WASAPI loopback, Opus 48 kHz stereo) to viewers that
  list `audio-system`. A session carries host sound or the voice call, never both; the viewer's "Host sound"
  toolbar button switches (`set-host-sound`), on by default. Older peers keep the voice call.
- Settings › This device › Audio › Microphone: whether this device's microphone is on when a session starts (on
  by default in every edition). Viewers can turn the host's microphone on and off from the toolbar ("Host mic",
  hosts listing `remote-mic` only).
- "What's new" modal after an update, built from this changelog's `### Highlights` (Close / Don't show again);
  not in the Host edition.
- `opendesk update` shows a banner and live progress (check, download, verify, wait for sessions, install) read
  from the service's `progress.json`; `--no-wait` keeps the old behaviour, `opendesk update status` shows the
  last phase. `opendesk update --now` installs right away even while sessions are active (they are disconnected);
  without it the install still waits until no session runs.

- Session resume: when a client's relay connection drops, its sessions wait 30 s instead of ending. The relay
  hands peers listing `session-resume` a token in `registered-ack`; reconnecting with it restores the sessions
  (`session-suspended` / `session-resumed` to the partner, host list shows `reconnecting`). During the wait a live
  P2P path keeps carrying video and input, P2P candidates are gathered again after the resume, and the session tab
  shows "Reconnecting… (N s)". Older peers end the session as before; `OPENDESK_SESSION_RESUME=0` turns it off.

### Fixed
- Copying several files from a viewer to a host delivered only one: a second clipboard change from Explorer for
  the same copy is now recorded, and the host pulls at most 2 files at once.
- Dragging on a Windows host (terminal text selection, window resize): pointer moves are injected as absolute
  `SendInput`, and a pending mouse move is sent before its button event.
- Relay: moving the mouse over a host whose link stalls for a moment no longer closes the connection. Queued
  mouse moves from the same viewer are merged (newest position wins, order with clicks and keys kept), and a
  receiver is closed only after its control queue has been stuck for 5 s (was 500 ms).
  `OPENDESK_RELAY_COALESCE_MOVES=0` turns merging off.

## [1.2.1] - 2026-10-29

### Added
- Performance presets: one "Performance" setting (Low / Medium / High) replaces the frame-rate picker in the relay
  settings dialog. Low streams 30 FPS at half the H.264 bitrate, Medium (the default for new installs) 60 FPS as
  before, High follows the viewer's monitor refresh rate at twice the bitrate and switches motion to H.264 at
  once. The congestion governor still lowers rate and bitrate on every preset. A changed preset applies to
  running sessions without reconnecting (`set-performance`); older hosts keep using the `fps-N` cap. Existing
  settings carry over: 30 FPS becomes Low, 60 Medium, Auto and Maximum High.
- Latency in the session stats overlay: Host, Network, Decode, Display and Total per frame, plus CPU and RAM of
  the viewer and the host process. Hosts stamp frames only for viewers that list `frame-stamp`; with older hosts
  those rows show "–".

### Changed
- "Host grab" in the stats overlay counts capture work only; waiting for the desktop to change is logged as
  `wait=` in `host.perf`.
- The relay keeps up to 32 client capabilities instead of 16.
- Above 60 FPS now works over the WebSocket relay too, not only over P2P or the UDP relay; a hardware H.264
  encoder on the host is still required. `OPENDESK_WS_HIGH_FPS=0` restores the old rule.
- While a hosted session's video goes over the WebSocket relay, the socket send buffer is 512 KiB
  (`OPENDESK_WS_SNDBUF`), so frames no longer queue in a multi-megabyte kernel buffer on a slow link.
- Saving the relay settings dialog with an unchanged address no longer reconnects (and ends running sessions).

## [1.2.0] - 2026-10-29

### Added
- Android: end-to-end encryption with desktop hosts (the same Noise_XX protocol as the desktop). Video, voice and
  input are sealed; the host's key is pinned on the first connection and a changed key closes the session with a
  dialog that can trust the new key. No touch or keystroke leaves the phone before the encryption is up.
- Android: framed key/delta video (`video-delta`), needed for the encryption and lighter on the network.
- `opendesk update [latest|<version>|status]`: install the newest release or a chosen one (newer or older; it then
  stays on it), and show the update state. `opendesk rollback`, `pin`, `unpin` and `version` are commands now;
  the older `--update-now`, `--rollback`, `--pin-version` and `--unpin` still work.
- Auto-update is live: the release signing key is set, so Windows installs from this version on update
  themselves from signed manifests.
- `SECURITY.md` (private vulnerability reports), `CLA.md` with a CLA check on pull requests, `MAINTAINERS.md`.

### Changed
- A host whose key was pinned but that no longer offers end-to-end encryption now closes the session (like a
  changed key) instead of only warning; `opendesk trust <id>` accepts it.

### Fixed
- `opendesk help` and every other command printed its output twice in a terminal.
- A mistyped command (`opendesk updte`) started the app silently; it now prints the help.
- `opendesk help` no longer prints the device status; `opendesk status` does.

## [1.1.3] - 2026-10-28

### Added
- UDP relay: when two clients cannot reach each other directly (networks that drop UDP from unknown addresses),
  the direct path runs through the relay's UDP forwarder instead of the WebSocket relay. No router settings
  needed; the datagrams stay end-to-end encrypted and the direct route still wins when it works. Enabled on the
  relay with `OPENDESK_UDP_RELAY_PUBLIC` (needs a public UDP port, e.g. a VPS); the session overlay shows
  `Relay (UDP)`. `OPENDESK_UDP_RELAY=0` on a client turns it off.

### Fixed
- P2P candidates are no longer lost when the relay sits behind a tunnel: the relay accepts short bursts of
  signals and clients send their candidates again while probing.
- STUN retries lost requests and falls back to a second server, so a single lost datagram no longer costs the
  public candidate.
- A host without a microphone no longer logs a warning every 500 ms.
- Logs show the NAT type, the partner's candidates and how many datagrams arrived, to diagnose failed P2P paths.

## [1.1.2] - 2026-10-28

### Added
- End-to-end encryption: when both sides run this version, video, voice, input, clipboard and file chunks are
  encrypted between the two devices (Noise_XX); the relay forwards them without being able to read them. The
  host's key is pinned on the first connection and a changed key closes the session with a warning
  (`opendesk trust <id>` accepts it, e.g. after a reinstall). `opendesk status` shows this device's fingerprint.
  Sessions with older versions keep working, unencrypted end to end. `OPENDESK_E2E=0` turns it off.
- Frame rates above 60: a viewer asks for its monitor's refresh rate (server settings dialog: Auto / 30 / 60 / Maximum) and a
  host on a 120/144/240 Hz monitor streams up to that rate over a direct (P2P) path with a hardware H.264
  encoder. Relayed sessions, software encoders and older partners stay at 60. Under congestion the rate steps
  down (144 → 120 → 90 → 60) before quality drops. `OPENDESK_MAX_FPS=60` restores the 60 FPS limit.
- Session stats overlay: RTT, path, encryption, bitrate, shown vs. target frame rate, decode time, the host's
  encoder and capture/encode times, dropped frames and congestion.
- Opus voice (about 30 kbps instead of 768 kbps raw PCM) when both sides support it.
- Auto-update infrastructure for the Windows service: signed manifests, verified downloads into a folder only
  SYSTEM and Administrators can write, a health check that rolls a failed update back, and
  `opendesk --update-now`, `--rollback`, `--pin-version`, `--unpin`. Not active in this release: no release
  signing key is configured yet, so no update is ever installed.

### Changed
- The installer runs in 64-bit mode and installs to `Program Files`; 1.0.x installs in `Program Files (x86)`
  are migrated automatically (custom folders are kept). Device ID, settings and history are unchanged.
- File transfers send 128 KiB binary chunks instead of base64 JSON when partner and relay support it.
- The relay writes to each client from one queue with priorities (input and control first, then voice, video,
  files), so a slow receiver no longer holds up its sender.
- Above 60 FPS, H.264 takes over any change bigger than typing at once; typing stays on sharp JPEG regions.

### Performance
- Idle in the tray: the relay connection loop backs off and Windows runs the process under EcoQoS while no
  session is active, far fewer wakeups.
- Hardware H.264 above 60 FPS no longer waits for each frame's own output (one frame more latency), and the
  colour conversion uses AVX2 where available: about 3 ms per frame instead of 11 ms on Intel Quick Sync.
  The 60 FPS path also gets the faster conversion.
- Viewer: the decoder wakes on new frames instead of polling, frames are coalesced while the UI is busy and
  their buffers reused, and only changed session fields are written per frame.
- The host waits on the video gate instead of polling it every millisecond.
- Release binary built with fat LTO and stripped (about 15 MB instead of 35 MB).

### Fixed
- `opendesk.trace` no longer grows without bound: it rotates at 10 MB.
- `config.json` and `history.json` are written atomically, so a crash or power loss cannot leave them broken.
- A panic is logged with its thread and backtrace; a crashed capture, decoder or relay thread ends its session
  cleanly (keys released on the host) or restarts, instead of leaving a frozen session. Locks no longer poison.
- Clipboard text no longer overtakes the sender's queued file messages through the relay.
- The tray icon is loaded from the exe's own resource.

## [1.0.2] - 2026-10-26

### Fixed
- Windows hosts no longer grow by about 60 MB every time the stream is rebuilt (viewer window resized,
  resolution changed): hardware H.264 encoders are now shut down when replaced.
- Ctrl+V of files copied before the session (or before the host had focus) did nothing; they are now sent and
  pasted like a drop.
- An auto-paste no longer pastes an older transfer when the host's clipboard was busy: the clipboard is retried,
  checked, and given time to reach Explorer before Ctrl+V.
- The service's SYSTEM agent no longer advertises clipboard file offers, which the user's Explorer could not
  pull from; partners send copied files as normal transfers instead.
- Keys reach the host as a physical keyboard would send them (scan code, extended-key flag), and the viewer's
  keyboard hook is reinstalled for every session.
- Headless edition: a Start Menu launch with the service installed no longer waits 20 s for a tray window.
- Copy and paste from the PC being controlled to the viewer (text, files and folders) did nothing when OpenDesk
  runs through the service: Windows lets the SYSTEM agent see that the clipboard changed but not what is on it.
  The agent now reads the clipboard through `OpenDesk.exe --clipboard-read`, started as the logged-on user
  (about 0.1 s per copy). The same applied to Ctrl+V of text on a viewer running through the service.
- Win and Alt+Tab from keyboards whose keys pass through a keyboard tool (PowerToys, AutoHotkey, laptop hotkey
  utilities) stayed on the viewer's PC; they are forwarded too now.
- Copied text could be lost when another program (Windows clipboard history, a clipboard manager) held the
  clipboard at that moment; reading and writing it is now retried, and a failure is logged.
- Win, Alt+Tab and the other system shortcuts never reached the host on Windows viewers: while the OpenDesk
  window was in front, Windows skipped every low-level keyboard hook because the UI toolkit registers the
  keyboard for raw input. OpenDesk now drops that registration (typing is unaffected), and the hook runs on its
  own thread and recognises OpenDesk's window by process, not by a handle looked up by title.
- The pointer disappeared over the remote screen after Win, Alt+Tab or typing on the host: Windows hides the
  host's cursor for keyboard use and only shows it again on mouse input, which moving the cursor did not count
  as. The host now sends mouse input with every move, and the viewer always shows its pointer over the remote
  screen.
- `docker-compose.yml` pulls the relay image of a release (`opendesk-relay:1.0.1`) instead of `latest`;
  `RELAY_VERSION` in `.env` picks another one.

### Changed
- The log shows clipboard text sent and received (length only, never the content) and why a Win / Alt+Tab
  press stayed on the viewer's PC.

## [1.0.1] - 2026-10-26

### Added
- Windows: the installer sets up the `OpenDeskService` service, which runs OpenDesk as SYSTEM in the logged-on
  user's session. Viewers can now see and click the UAC prompt and unlock the lock screen, as if they sat at the
  machine. Settings stay in the user's profile; the elevated logon task remains as the fallback.
- A "File transfers" panel shows every sent and received file with a progress bar, size, speed and the
  result. Pressing Ctrl+V again while the same files are still on their way no longer sends them twice.

### Known limitations
- The logon screen after a reboot or sign-out, Remote Desktop sessions and Ctrl+Alt+Del are still not reachable.
- With the service, the OpenDesk window on the host runs as SYSTEM: install it only where you trust the local
  users.

## [1.0.0] - 2026-10-25

First public release.

### Clients
- Desktop client for **Windows** and **Linux** (X11; Wayland sessions are viewer-only) in three editions:
  standard, admin and headless host. Installers for Windows, `.deb` packages and a `.tar.gz` for Linux.
- **Android** app as a viewer: one host at a time with touch gestures, zoom and a soft keyboard. The app cannot be
  controlled and asks only for internet access and, when the microphone is switched on, audio recording.
- **Multi-session**: up to four hosts at once from one desktop viewer, as tabs or a split grid.
- Capture with DXGI (GDI fallback) on Windows and X11/MIT-SHM on Linux; changed regions as JPEG atlases, H.264
  for motion (Media Foundation on Windows, Cisco OpenH264 on Linux when installed); stream size follows the
  viewer window.
- Direct encrypted UDP path between desktops (Noise protocol) with automatic fallback to the relay.
- Two-way voice, clipboard text sync, file transfer, multi-monitor picker, cursor shape mirroring.
- Windows hosts: privacy screen, blocking the host's physical input, unattended start at logon with a watchdog.
- Windows viewers forward system keys straight from the keyboard (Win, Win+key, Alt+Tab, Alt+Esc, Alt+F4,
  Alt+Space, Ctrl+Esc, Ctrl+Shift+Esc, PrintScreen); Linux viewers keep a shortcut menu.

### Administration (admin edition)
- **Monitor wall**: a read-only CCTV-style grid (2×2, 3×3, 4×4) of every online host, with paging, automatic
  page rotation and full screen. Thumbnails are streamed only for the visible page and only when the screen
  changes; watching never takes one of the four session slots.
- **Client token**: an allowlist of devices on the relay (Settings › Security). Listed devices receive their token
  automatically on their first connection (trust on first use); tokens can be reset or revoked.
- **Device names** set by administrators, stored on the relay and shown everywhere.

### Relay
- Single Go binary backed by PostgreSQL; schema migrations run automatically at start (`0001`-`0003`).
- Docker image `ghcr.io/abdullah-fikri/opendesk-relay` for `linux/amd64` and `linux/arm64`.
- Optional per-device credentials (`OPENDESK_DEVICE_CREDENTIALS`), token-protected `/metrics`, `OPENDESK_P2P_DISABLED`.

### Security notes
- With neither the client token nor `OPENDESK_DEVICE_CREDENTIALS` enabled the relay is open: any client may claim
  the administrator role. Turn one of them on before exposing a relay to the internet
  (see `docs/features/device-security.md`).
- When an administrator changes a connected device's role, the new role applies from that device's next
  connection.

### Known limitations
- Hosts on Wayland, macOS and Android cannot be controlled.
- Ctrl+Alt+Del, the UAC prompt and the lock screen are reachable only when the host runs as SYSTEM; no Windows
  service that does this ships yet.
- Windows binaries are not code-signed yet (SmartScreen warns on first run); Linux packages are unsigned `.deb`
  files. Verify downloads against `SHA256SUMS.txt`.

[1.7.0]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.7.0
[1.6.0]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.6.0
[1.5.0]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.5.0
[1.4.1]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.4.1
[1.4.0]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.4.0
[1.3.1]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.3.1
[1.3.0]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.3.0
[1.2.1]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.2.1
[1.2.0]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.2.0
[1.1.3]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.1.3
[1.1.2]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.1.2
[1.0.2]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.0.2
[1.0.1]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.0.1
[1.0.0]: https://github.com/abdullah-fikri/opendesk/releases/tag/v1.0.0
