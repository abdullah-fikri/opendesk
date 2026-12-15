//! Binds every `MainWindow` callback to a use case. Callbacks only translate widget arguments; decisions
//! live in the service layer.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use slint::{ComponentHandle, Timer, TimerMode};

use super::{MainWindow, dashboard_model, file_browser_model as browser, transfer_model};
use crate::domain::desk_id;
use crate::domain::keyboard::Mods;
use crate::domain::mcp::McpCapabilities;
use crate::domain::performance::Performance;
use crate::protocol::ClientMessage;
use crate::service::context::Ctx;
use crate::service::history::History;
use crate::service::viewer::controller::{self, Mouse};
use crate::service::{host, mcp, sessions, settings};

/// Resizes reach the host this long after resizing stops: each one recreates its capturer and costs a key frame.
const VIEWPORT_DEBOUNCE: Duration = Duration::from_millis(300);

thread_local! {
    /// Debounce timer per session for viewport reports.
    static VIEWPORT_TIMERS: RefCell<HashMap<String, Rc<Timer>>> = RefCell::new(HashMap::new());
}

/// Registers a callback that receives the window and the context.
macro_rules! on {
    ($win:expr, $ctx:expr, $setter:ident, |$w:ident, $c:ident $(, $arg:ident)*| $body:expr) => {{
        let weak = $win.as_weak();
        let ctx = Arc::clone($ctx);
        $win.$setter(move |$($arg),*| {
            if let Some($w) = weak.upgrade() {
                let $c = &ctx;
                $body
            }
        });
    }};
}

/// Wires the dashboard, hosting and viewer-session callbacks.
pub fn bind(win: &MainWindow, ctx: &Ctx, history: &Arc<History>) {
    bind_dashboard(win, ctx, history);
    bind_hosting(win, ctx);
    bind_sessions(win, ctx);
    win.on_dismiss_transfer(|id| transfer_model::remove_finished(&id));
    win.on_cancel_transfers(crate::service::file_transfer::cancel_sends);
    bind_device_settings(win, ctx);
    #[cfg(feature = "admin")]
    bind_monitor_wall(win, ctx);
    #[cfg(feature = "admin")]
    bind_settings(win, ctx);
    #[cfg(feature = "admin")]
    bind_communities(win, ctx);
}

/// Admin edition only: deleting offline devices and managing communities, all kept by the relay. Each change is
/// sent as is; the relay validates it (administrator, names, limits) and answers every administrator with a
/// fresh `community-list` / `host-list`, or this one with an `error` shown in the status line.
#[cfg(feature = "admin")]
fn bind_communities(win: &MainWindow, ctx: &Ctx) {
    use super::community_model;

    win.on_community_view_changed(community_model::refresh);
    win.on_manage_changed(community_model::refresh);
    win.on_open_group_picker(|_| community_model::refresh());
    on!(win, ctx, on_community_save, |_w, c, kind, target, name, icon, color| {
        let (target, name, icon, color) =
            (target.to_string(), name.trim().to_string(), icon.to_string(), color.to_string());
        let msg = match kind {
            1 => ClientMessage::CommunityCreate { name, icon, color },
            2 => ClientMessage::CommunityUpdate { community_id: target, name, icon, color },
            3 => ClientMessage::GroupCreate { community_id: target, name },
            4 => ClientMessage::GroupRename { group_id: target, name },
            _ => return,
        };
        c.send(msg);
    });
    on!(win, ctx, on_community_confirm, |_w, c, kind, target| {
        let msg = match kind.as_str() {
            "delete-hosts" => ClientMessage::HostDelete {
                target_cleans: target.split(',').map(desk_id::clean).filter(|id| !id.is_empty()).collect(),
            },
            "delete-community" => ClientMessage::CommunityDelete { community_id: target.to_string() },
            "delete-group" => ClientMessage::GroupDelete { group_id: target.to_string() },
            _ => return,
        };
        c.send(msg);
    });
    on!(win, ctx, on_set_group_member, |_w, c, group, id, member| {
        if group.is_empty() {
            return;
        }
        let ids = vec![desk_id::clean(&id)];
        let (add, remove) = if member { (ids, Vec::new()) } else { (Vec::new(), ids) };
        c.send(ClientMessage::GroupMembers { group_id: group.to_string(), add, remove });
    });
    // Bulk delete: what the Offline section shows right now (search, sidebar filter and group applied).
    on!(win, ctx, on_prompt_delete_offline, |w, _c| {
        use slint::Model;
        let ids: Vec<String> = w.get_hosts_offline().iter().map(|h| h.desk_id.to_string()).collect();
        if ids.is_empty() {
            return;
        }
        let n = ids.len();
        w.set_confirm_target(ids.join(",").into());
        w.set_confirm_title(
            if n == 1 { "Delete 1 offline device?".to_string() } else { format!("Delete {n} offline devices?") }.into(),
        );
        w.set_confirm_body(
            "They are removed from the device list and from every group. A device that connects to this relay \
             again shows up again."
                .into(),
        );
        w.set_confirm_kind("delete-hosts".into());
    });
}

/// Settings › This device: kept in the local `config.json`. Bound in every edition so the settings stay one
/// code path; only the admin edition shows the page today.
fn bind_device_settings(win: &MainWindow, ctx: &Ctx) {
    let (weak, ctx) = (win.as_weak(), Arc::clone(ctx));
    win.on_save_pointer_lock(move |on| {
        settings::set_pointer_lock(on);
        controller::set_pointer_lock_allowed(&ctx, on);
        if let Some(w) = weak.upgrade() {
            w.set_pointer_lock(on);
        }
    });
    let weak = win.as_weak();
    win.on_whats_new_closed(settings::whats_new_seen);
    win.on_save_appearance(settings::set_appearance);
    win.on_save_accent(settings::set_accent);
    win.on_copy_device_id(move |id| {
        let _ = core_engine::clipboard::set_text(&id);
    });
    win.on_save_mic_on_at_start(move |on| {
        settings::set_mic_on_at_start(on);
        if let Some(w) = weak.upgrade() {
            w.set_mic_on_at_start(on);
        }
    });
}

/// Admin edition only: Settings › Security › Client token and device names, all kept by the relay.
#[cfg(feature = "admin")]
fn bind_settings(win: &MainWindow, ctx: &Ctx) {
    on!(win, ctx, on_security_refresh, |_w, c| c.send(ClientMessage::SecurityGet));
    on!(win, ctx, on_security_set_enabled, |_w, c, enabled| c.send(ClientMessage::SecuritySet { enabled }));
    on!(win, ctx, on_security_add, |w, c, id, admin| {
        let clean = desk_id::clean(&id);
        if desk_id::is_valid(&clean) {
            c.send(ClientMessage::SecurityAllow { target_id: clean, admin });
        } else {
            w.set_status_text("Enter a valid 9-digit device ID.".into());
        }
    });
    on!(win, ctx, on_security_add_online, |_w, c| c.send(ClientMessage::SecurityAllowOnline));
    on!(win, ctx, on_security_remove, |_w, c, id| {
        c.send(ClientMessage::SecurityRemove { target_clean: desk_id::clean(&id) })
    });
    on!(win, ctx, on_security_reset, |_w, c, id| {
        c.send(ClientMessage::SecurityReset { target_clean: desk_id::clean(&id) })
    });
    on!(win, ctx, on_save_host_alias, |_w, c, id, alias| {
        c.send(ClientMessage::HostRename { target_clean: desk_id::clean(&id), alias: alias.trim().to_string() })
    });
}

/// Admin edition only: other editions leave these callbacks unbound and never show the wall.
#[cfg(feature = "admin")]
fn bind_monitor_wall(win: &MainWindow, ctx: &Ctx) {
    use crate::service::monitor_wall as wall;
    on!(win, ctx, on_open_monitor, |_w, c| wall::open(c));
    on!(win, ctx, on_close_monitor, |_w, c| wall::close(c));
    on!(win, ctx, on_monitor_step_page, |_w, c, delta| wall::step_page(c, delta));
    on!(win, ctx, on_monitor_set_grid, |_w, c, grid| wall::set_grid(c, grid));
    on!(win, ctx, on_monitor_set_rotation, |_w, c, on, secs| wall::set_rotation(c, on, secs));
    on!(win, ctx, on_monitor_set_all, |_w, c, all| wall::set_all(c, all));
    on!(win, ctx, on_monitor_toggle_host, |_w, c, id| wall::toggle_host(c, &id));
}

fn bind_dashboard(win: &MainWindow, ctx: &Ctx, history: &Arc<History>) {
    let hist = Arc::clone(history);
    on!(win, ctx, on_request_connect, |_w, c, target| {
        let clean = desk_id::clean(&target);
        c.ui.history(hist.touch(&clean));
        let alias = hist.alias_of(&clean);
        let formatted = desk_id::format(&clean);
        let (title, subtitle) = if alias.is_empty() { (formatted, String::new()) } else { (alias, formatted) };
        controller::request_connect(c, &clean, title, subtitle);
    });
    on!(win, ctx, on_copy_local_id, |w, c| {
        if core_engine::clipboard::set_text(&desk_id::format(&c.local_id)) {
            c.mark_clipboard_synced();
            w.set_status_text("ID copied".into());
        } else {
            w.set_status_text("Clipboard is busy; try again".into());
        }
    });
    on!(win, ctx, on_refresh_hosts, |_w, c| c.send(ClientMessage::GetHosts));
    win.on_list_search_edited(dashboard_model::search_edited);
    win.on_host_filter_changed(dashboard_model::refresh);
    on!(win, ctx, on_list_move_selection, |w, _c, delta| dashboard_model::move_selection(&w, delta));
    on!(win, ctx, on_list_connect_selected, |w, _c| dashboard_model::connect_selected(&w));
    on!(win, ctx, on_save_gateway_url, |_w, c, url| settings::set_gateway(c, &url));
    on!(win, ctx, on_save_performance, |w, c, index| {
        let preset = Performance::from_index(index);
        settings::set_performance(c, preset);
        w.set_performance(preset.index());
    });
    on!(win, ctx, on_open_rename, |w, _c, id, alias| {
        w.set_rename_target_id(id);
        w.set_rename_input_val(alias);
        w.set_show_rename_modal(true);
    });
    let hist = Arc::clone(history);
    on!(win, ctx, on_save_rename, |_w, c, id, alias| c.ui.history(hist.rename(&id, &alias)));
    let hist = Arc::clone(history);
    on!(win, ctx, on_delete_history, |_w, c, id| c.ui.history(hist.remove(&id)));
}

fn bind_hosting(win: &MainWindow, ctx: &Ctx) {
    on!(win, ctx, on_hosting_send_files, |_w, c| controller::pick_and_send_files(c, &c.partner()));
    on!(win, ctx, on_hosting_toggle_mic, |_w, c| host::toggle_mic(c));
    on!(win, ctx, on_end_hosting, |_w, c| sessions::end_hosting(c));
}

/// A session's canvas changed size: remembered now, reported to the host once resizing stops.
pub(super) fn viewport_resized(c: &Ctx, id: &str, width: i32, height: i32) {
    controller::viewport_changed(c, id, width, height);
    let timer = VIEWPORT_TIMERS
        .with(|t| Rc::clone(t.borrow_mut().entry(id.to_string()).or_insert_with(|| Rc::new(Timer::default()))));
    let (ctx, id) = (Arc::clone(c), id.to_string());
    timer.start(TimerMode::SingleShot, VIEWPORT_DEBOUNCE, move || controller::report_viewport(&ctx, &id));
}

/// A session closed: its pending viewport report and drop rectangle are dropped.
pub(super) fn forget_viewport(id: &str) {
    VIEWPORT_TIMERS.with(|t| t.borrow_mut().remove(id));
    crate::service::viewer::drop_point::forget(id);
}

fn bind_sessions(win: &MainWindow, ctx: &Ctx) {
    on!(win, ctx, on_focus_session, |w, c, id| {
        controller::focus(c, &id);
        w.set_show_new_session(false);
    });
    on!(win, ctx, on_close_session, |_w, c, id| {
        forget_viewport(&id);
        controller::close(c, &id, None);
    });
    on!(win, ctx, on_set_view_layout, |_w, c, layout| controller::set_layout(c, layout));
    on!(win, ctx, on_new_session_page, |w, _c| w.set_show_new_session(true));

    on!(win, ctx, on_session_mouse_move, |_w, c, id, x, y| controller::mouse(c, &id, Mouse::Move, x, y));
    on!(win, ctx, on_session_mouse_down, |_w, c, id, x, y, b| controller::mouse(c, &id, Mouse::Down(b), x, y));
    on!(win, ctx, on_session_mouse_up, |_w, c, id, x, y, b| controller::mouse(c, &id, Mouse::Up(b), x, y));
    on!(win, ctx, on_session_mouse_wheel, |_w, c, id, x, y, dx, d| controller::mouse(
        c,
        &id,
        Mouse::Wheel(dx, d),
        x,
        y
    ));
    on!(win, ctx, on_session_key_event, |_w, c, id, text, pressed, repeat, ctrl, alt, shift| {
        controller::key_event(c, &id, &text, pressed, repeat, Mods { ctrl, alt, shift });
    });
    on!(win, ctx, on_session_release_keys, |_w, c, id| controller::release_keys(c, &id));
    on!(win, ctx, on_session_frame_rect, |_w, _c, id, x, y, w, h| {
        crate::service::viewer::drop_point::set_rect(&id, [x, y, w, h]);
    });
    on!(win, ctx, on_session_viewport_resized, |_w, c, id, width, height| viewport_resized(c, &id, width, height));

    // Actions on a connected session only.
    on!(win, ctx, on_select_monitor, |_w, c, id, index| {
        if c.viewers.is_live(&id) {
            controller::select_monitor(c, &id, index);
        }
    });
    on!(win, ctx, on_session_send_files, |_w, c, id| {
        if c.viewers.is_live(&id) {
            controller::pick_and_send_files(c, &id);
        }
    });
    on!(win, ctx, on_browse_device, |w, c, id, name| {
        let clean = crate::domain::desk_id::clean(&id);
        if !clean.is_empty() {
            browser::open(&w, c, &clean, &name);
        }
    });
    on!(win, ctx, on_browser_close, |w, _c| browser::close(&w));
    on!(win, ctx, on_browser_local_up, |w, _c| browser::up(&w, false));
    on!(win, ctx, on_browser_remote_up, |w, _c| browser::up(&w, true));
    on!(win, ctx, on_browser_local_go, |w, _c, p| browser::go_local(&w, p.to_string()));
    on!(win, ctx, on_browser_remote_go, |w, _c, p| browser::go_remote(&w, p.to_string()));
    on!(win, ctx, on_browser_select, |w, _c, remote, i, mode| browser::select(&w, remote, i.max(0) as usize, mode));
    on!(win, ctx, on_browser_action, |w, _c, remote, what| browser::action(&w, remote, &what));
    on!(win, ctx, on_browser_rename, |w, _c, remote, name| browser::rename(&w, remote, name.to_string()));
    on!(win, ctx, on_browser_delete, |w, _c, remote| browser::delete(&w, remote));
    on!(win, ctx, on_browser_sort, |w, _c, remote, key| browser::sort(&w, remote, key));
    on!(win, ctx, on_browser_local_open, |w, _c, i| browser::open_entry(&w, false, i.max(0) as usize));
    on!(win, ctx, on_browser_remote_open, |w, _c, i| browser::open_entry(&w, true, i.max(0) as usize));
    on!(win, ctx, on_browser_local_mkdir, |w, _c, n| browser::mkdir(&w, false, n.to_string()));
    on!(win, ctx, on_browser_remote_mkdir, |w, _c, n| browser::mkdir(&w, true, n.to_string()));
    on!(win, ctx, on_browser_upload, |w, _c| browser::upload(&w));
    on!(win, ctx, on_browser_download, |w, _c| browser::download(&w));
    on!(win, ctx, on_browser_refresh, |w, _c| browser::refresh(&w));
    on!(win, ctx, on_browser_search, |w, _c, remote, q| browser::set_search(&w, remote, q.to_string()));
    on!(win, ctx, on_set_stats_overlay, |_w, c, on| controller::set_stats_overlay(c, on));
    on!(win, ctx, on_session_toggle_mic, |_w, c, id| {
        if c.viewers.is_live(&id) {
            controller::toggle_mic(c, &id);
        }
    });
    on!(win, ctx, on_session_set_host_mic, |_w, c, id, on| {
        if c.viewers.is_live(&id) {
            controller::set_host_mic(c, &id, on);
        }
    });
    on!(win, ctx, on_session_toggle_host_sound, |_w, c, id| {
        if c.viewers.is_live(&id) {
            controller::toggle_host_sound(c, &id);
        }
    });
    on!(win, ctx, on_session_set_privacy, |_w, c, id, mode| {
        if c.viewers.is_live(&id) {
            controller::set_privacy(c, &id, mode);
        }
    });
    on!(win, ctx, on_session_toggle_block_input, |_w, c, id| {
        if c.viewers.is_live(&id) {
            controller::toggle_block_input(c, &id);
        }
    });
    on!(win, ctx, on_session_shortcut, |_w, c, id, name| {
        if c.viewers.is_live(&id) {
            controller::shortcut(c, &id, &name);
        }
    });
    // Settings may change while a session connects; they are sent once it is up.
    on!(win, ctx, on_session_set_resolution, |_w, c, id, mode| controller::set_resolution(c, &id, mode));
    on!(win, ctx, on_session_set_audio_quality, |_w, c, id, quality| controller::set_audio_quality(c, &id, quality));

    // ---- AI Agents (MCP) settings & interactive permission dialog ----
    on!(win, ctx, on_mcp_reload, |w, _c| {
        w.set_mcp_json_error("".into());
        w.set_mcp_json_saved(false);
        super::refresh_mcp(&w);
    });
    on!(win, ctx, on_mcp_save_globals, |_w, c, enabled, host_accept, host_elevated, default_policy| {
        mcp::set_globals(c, enabled, host_accept, host_elevated, default_policy);
    });
    on!(win, ctx, on_mcp_save_default_caps, |_w, c, cli_exec, cli_elevated, file_read, file_write, screenshot| {
        mcp::set_default_capabilities(c, McpCapabilities { cli_exec, cli_elevated, file_read, file_write, screenshot });
    });
    on!(win, ctx, on_mcp_upsert_peer, |w,
                                       c,
                                       id,
                                       label,
                                       policy,
                                       cli_exec,
                                       cli_elevated,
                                       file_read,
                                       file_write,
                                       screenshot| {
        let caps = McpCapabilities { cli_exec, cli_elevated, file_read, file_write, screenshot };
        if let Err(err) = mcp::upsert_peer(c, &id, label.to_string(), policy, caps) {
            w.set_status_text(err.into());
        }
    });
    on!(win, ctx, on_mcp_remove_peer, |_w, c, id| mcp::remove_peer(c, &id));
    on!(win, ctx, on_mcp_revoke_session, |_w, c, id| mcp::revoke_session(c, &id));
    on!(win, ctx, on_mcp_save_raw_json, |w, c, raw| {
        match mcp::save_raw_json(c, &raw) {
            Ok(()) => {
                w.set_mcp_json_error("".into());
                w.set_mcp_json_saved(true);
            }
            Err(err) => {
                w.set_mcp_json_saved(false);
                w.set_mcp_json_error(err.into());
            }
        }
    });
    on!(win, ctx, on_mcp_copy_text, |_w, _c, text| {
        let _ = core_engine::clipboard::set_text(&text);
    });
    on!(win, ctx, on_mcp_prompt_respond, |_w,
                                          _c,
                                          req_id,
                                          dec,
                                          cli_exec,
                                          cli_elevated,
                                          file_read,
                                          file_write,
                                          screenshot| {
        mcp::resolve_permission(
            req_id as u64,
            dec,
            McpCapabilities { cli_exec, cli_elevated, file_read, file_write, screenshot },
        );
    });
}
