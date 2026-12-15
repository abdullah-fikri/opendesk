//! Presentation layer: the Slint window (`ui/*.slint`), its callbacks, the presenter that applies service
//! events to it, the tray icon and drag-and-drop. Nothing here decides behavior; callbacks call services.

mod callbacks;
#[cfg(feature = "admin")]
mod community_model;
mod dashboard_model;
mod detached;
mod file_browser_model;
mod gl_frames;
#[cfg(feature = "admin")]
mod monitor_wall_model;
mod presenter;
mod session_model;
mod splash;
mod transfer_model;
mod view_model;
mod window_frame;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use core_engine::capture::HostSupport;
use slint::ComponentHandle;

use crate::domain::desk_id;
use crate::domain::edition::Edition;
use crate::domain::settings::Settings;
use crate::infra::tray::{SystemTray, TrayAction, bring_main_window_to_front};
use crate::infra::{autostart, logger, privacy, window};
use crate::service::context::Ctx;
use crate::service::file_transfer::{self, offer, sender};
use crate::service::history::History;
use crate::service::sessions;
use crate::service::viewer::drop_point;

pub use presenter::SlintUi;
use splash::play_on_launch as play_launch_splash;
pub use splash::start as start_splash;

slint::include_modules!();

thread_local! {
    /// Re-reads the system's light/dark setting while the app runs.
    static SYSTEM_THEME_TIMER: slint::Timer = slint::Timer::default();
}

/// Keeps `Theme.system-dark` in step with the system's app setting where the platform has a direct reading
/// (Windows registry); elsewhere Slint's own report stays bound. A registry read every 2 s costs nothing.
fn follow_system_theme(win: &MainWindow) {
    let Some(dark) = crate::infra::system_theme::apps_dark() else { return };
    win.global::<Theme>().set_system_dark(dark);
    let weak = win.as_weak();
    SYSTEM_THEME_TIMER.with(|t| {
        t.start(slint::TimerMode::Repeated, Duration::from_secs(2), move || {
            let (Some(w), Some(dark)) = (weak.upgrade(), crate::infra::system_theme::apps_dark()) else { return };
            let theme = w.global::<Theme>();
            if theme.get_system_dark() != dark {
                theme.set_system_dark(dark);
            }
        });
    });
}

/// Fills the window with its initial state and binds every callback.
pub fn bind(win: &MainWindow, ctx: &Ctx, history: &Arc<History>, settings: &Settings) {
    win.set_local_desk_id(desk_id::format(&ctx.local_id).into());
    win.set_gateway_url(settings.gateway_url.as_str().into());
    win.set_performance(settings.performance().index());
    win.set_mic_on_at_start(settings.mic_on_at_start());
    win.set_pointer_lock(settings.pointer_lock());
    win.global::<Theme>().set_appearance(settings.appearance());
    win.global::<Theme>().set_accent_index(settings.accent());
    follow_system_theme(win);
    crate::infra::pointer_lock::set_allowed(settings.pointer_lock());
    win.set_is_admin(ctx.edition == Edition::Admin);
    win.set_active_dashboard_tab(if ctx.edition == Edition::Admin { 1 } else { 0 });
    dashboard_model::set_history(view_model::history_items(&history.records()));
    // Windows viewers forward system keys through a keyboard hook; elsewhere a toolbar menu sends them.
    win.set_system_keys_menu(!privacy::SYSTEM_KEY_HOOK);
    if let HostSupport::Unsupported(reason) = core_engine::capture::host_support() {
        win.set_host_notice(reason.into());
    }
    // Shown once the window is visible and no session runs (the dialog's condition in `app_window.slint`).
    if let Some((title, body)) = crate::service::settings::whats_new(ctx.edition) {
        win.set_whats_new_title(title.into());
        win.set_whats_new_body(body.into());
        win.set_show_whats_new(true);
    }
    callbacks::bind(win, ctx, history);
    refresh_mcp(win);
    detached::bind(win, ctx);
    window_frame::bind(win);

    // Closing the window keeps OpenDesk running in the tray, so this device stays reachable.
    let title = ctx.window_title.clone();
    win.window().on_close_requested(move || {
        logger::info("ui", "Window closed; OpenDesk keeps running in the tray.");
        if window::NATIVE_HIDE {
            // Windows: hide the native window but keep Slint's event loop alive (it quits when its last window hides).
            window::hide_window_by_title(&title);
            slint::CloseRequestResponse::KeepWindowShown
        } else {
            // Elsewhere `app::run` keeps the event loop alive without a visible window.
            slint::CloseRequestResponse::HideWindow
        }
    });
}

/// Refreshes all MCP Settings properties (GUI list, switches, raw JSON and Docs snippet) from `service::mcp`.
pub(super) fn refresh_mcp(win: &MainWindow) {
    let snap = crate::service::mcp::snapshot();
    win.set_mcp_enabled(snap.config.enabled);
    win.set_mcp_host_accept(snap.config.host_accept_remote_cli);
    win.set_mcp_host_elevated(snap.config.host_allow_elevated);
    win.set_mcp_default_policy(snap.config.defaults.policy.index());
    win.set_mcp_def_cli_exec(snap.config.defaults.capabilities.cli_exec);
    win.set_mcp_def_cli_elevated(snap.config.defaults.capabilities.cli_elevated);
    win.set_mcp_def_file_read(snap.config.defaults.capabilities.file_read);
    win.set_mcp_def_file_write(snap.config.defaults.capabilities.file_write);
    win.set_mcp_def_screenshot(snap.config.defaults.capabilities.screenshot);
    let rows: Vec<McpPeerItem> = snap
        .peers
        .into_iter()
        .map(|p| McpPeerItem {
            desk_id: p.desk_id.into(),
            display_id: p.display_id.into(),
            label: p.label.into(),
            policy: p.policy.index(),
            session_granted: p.session_granted,
            cli_exec: p.capabilities.cli_exec,
            cli_elevated: p.capabilities.cli_elevated,
            file_read: p.capabilities.file_read,
            file_write: p.capabilities.file_write,
            screenshot: p.capabilities.screenshot,
        })
        .collect();
    win.set_mcp_peers(slint::ModelRc::new(slint::VecModel::from(rows)));
    win.set_mcp_raw_json(snap.raw_json.into());
    win.set_mcp_exe_path(snap.exe_path.into());
    win.set_mcp_snippet_json(snap.snippet_json.into());
}

/// Creates the tray icon. Keep the returned value alive for the lifetime of the app.
pub fn install_tray(win: &MainWindow, ctx: &Ctx) -> SystemTray {
    let weak = win.as_weak();
    let ctx = Arc::clone(ctx);
    let title = ctx.window_title.clone();
    SystemTray::new(&ctx.window_title.clone(), move |action| match action {
        TrayAction::ShowWindow => {
            bring_main_window_to_front(&title);
            let _ = weak.upgrade_in_event_loop(|w| {
                let _ = w.show();
            });
        }
        TrayAction::Launched => {
            bring_main_window_to_front(&title);
            let _ = weak.upgrade_in_event_loop(|w| {
                let _ = w.show();
                play_launch_splash(&w);
            });
        }
        TrayAction::DisconnectSession => {
            logger::info("ui", "Disconnecting every session from the tray.");
            sessions::disconnect_all(&ctx);
        }
        TrayAction::ReconnectRelay => ctx.relay.reconnect.store(true, Ordering::SeqCst),
        TrayAction::RestartApp => {
            logger::info("ui", "Restarting from the tray.");
            // The service starts its agent again within seconds; a copy started here would not be watched.
            if autostart::supervised_by_service() {
                std::process::exit(0);
            }
            if let Ok(exe) = std::env::current_exe() {
                let _ = std::process::Command::new(exe).args(std::env::args().skip(1)).spawn();
            }
            std::process::exit(0);
        }
        TrayAction::ExitApp => {
            logger::info("ui", "Exiting from the tray.");
            autostart::mark_intentional_stop();
            if sessions::disconnect_all(&ctx) > 0 {
                // Let the relay connection send the disconnects before the process ends.
                thread::sleep(Duration::from_millis(80));
            }
            std::process::exit(0);
        }
    })
}

/// Accepts files dropped on the window and sends them to the current partner. OLE drop registration must
/// happen on the UI thread once the native window exists, so it is retried for a few seconds after start.
/// `hide_after` hides the window once registered (background start).
pub fn enable_file_drop(win: &MainWindow, ctx: &Ctx, hide_after: bool) {
    if !window::FILE_DROP_SUPPORTED {
        // Files are sent with the toolbar's file picker instead.
        return;
    }
    let weak = win.as_weak();
    let ctx = Arc::clone(ctx);
    crate::infra::thread::spawn_named("file-drop-register", move || {
        for _ in 0..20 {
            thread::sleep(Duration::from_millis(250));
            let registered = Arc::new(AtomicBool::new(false));
            let (flag, drop_ctx, title) = (Arc::clone(&registered), Arc::clone(&ctx), ctx.window_title.clone());
            let browser_weak = weak.clone();
            let _ = weak.upgrade_in_event_loop(move |_| {
                let on_drop = move |paths: Vec<std::path::PathBuf>, at: Option<(i32, i32)>| {
                    // The file browser takes the drop while it is open (the window procedure runs on the UI thread).
                    if let Some(w) = browser_weak.upgrade()
                        && file_browser_model::on_external_drop(&w, paths.clone())
                    {
                        return;
                    }
                    let target = drop_ctx.partner();
                    if target.is_empty() {
                        return;
                    }
                    // Dropped on the remote picture of a host that takes drops: drag them onto what is there.
                    let point = at.and_then(|(x, y)| drop_point::norm_at(&target, x, y));
                    if point.is_some() && file_transfer::caps_of(&target).file_drop {
                        logger::info("ui", &format!("Files dropped at {point:?} of {target}'s screen."));
                        offer::offer_files_at(&drop_ctx, paths, target, point);
                    } else {
                        // Auto-paste into the Explorer folder open on the other side.
                        sender::send_files(&drop_ctx, paths, target, true);
                    }
                };
                if window::register_window_file_drop(&title, on_drop) {
                    logger::info("ui", "File drop target registered.");
                    if hide_after {
                        window::hide_window_by_title(&title);
                    }
                    flag.store(true, Ordering::SeqCst);
                }
            });
            thread::sleep(Duration::from_millis(80));
            if registered.load(Ordering::SeqCst) {
                return;
            }
        }
    });
}
