//! A viewer session in a window of its own: right-click a tab and it leaves the tab strip for a `ViewerWindow`
//! that moves, resizes and goes full screen by itself. The session keeps running (same registry entry, same
//! connection); only its row and its picture move. "Back to tabs" or the window's close button return it.

use std::cell::RefCell;
use std::sync::Arc;
use std::time::Duration;

use slint::winit_030::winit::event::WindowEvent;
use slint::winit_030::winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use slint::winit_030::{EventResult, WinitWindowAccessor};
use slint::{ComponentHandle, Timer, TimerMode, Weak};

use super::{MainWindow, Theme, ViewerWindow, callbacks, gl_frames, presenter, session_model};
use crate::domain::keyboard::Mods;
use crate::infra::{logger, privacy, window};
use crate::service::context::Ctx;
use crate::service::file_transfer::{self, offer, sender};
use crate::service::viewer::controller::{self, Mouse};
use crate::service::viewer::drop_point;

thread_local! {
    static MAIN: RefCell<Option<Weak<MainWindow>>> = const { RefCell::new(None) };
    /// Copies the main window's appearance to the session windows while any is open.
    static THEME_TIMER: Timer = Timer::default();
    /// Watches a session window being dragged: when the button is let go over the tab strip, it goes back.
    static DRAG_TIMER: Timer = Timer::default();
}

/// Height of the main window's tab strip, in logical pixels.
const STRIP_HEIGHT: f32 = 44.0;

/// Whether the cursor is over the main window's tab strip.
fn cursor_over_strip() -> bool {
    let Some((cx, cy)) = window::cursor_pos() else { return false };
    let Some(main) = MAIN.with_borrow(|m| m.as_ref().and_then(|w| w.upgrade())) else { return false };
    let (pos, size) = (main.window().position(), main.window().size());
    let strip = (STRIP_HEIGHT * main.window().scale_factor()) as i32;
    main.window().is_visible()
        && !main.window().is_minimized()
        && cx >= pos.x
        && cx < pos.x + size.width as i32
        && cy >= pos.y
        && cy < pos.y + strip
}

/// The session window `id` moved: once the mouse button is up, over the tab strip it rejoins the tabs
/// (dragging a tab back, as in a browser). Polls while the drag lasts.
fn watch_drag(ctx: &Ctx, id: &str) {
    let (ctx, id) = (Arc::clone(ctx), id.to_string());
    DRAG_TIMER.with(|t| {
        t.start(TimerMode::Repeated, Duration::from_millis(80), move || {
            if window::left_button_down() {
                return;
            }
            DRAG_TIMER.with(|t| t.stop());
            if cursor_over_strip() && session_model::is_detached(&id) {
                attach(&ctx, &id);
            }
        });
    });
}

/// Session windows follow the main window's light/dark setting (the system's, or the one picked in Settings).
fn follow_theme() {
    THEME_TIMER.with(|t| {
        t.start(TimerMode::Repeated, Duration::from_secs(1), || {
            let Some(main) = MAIN.with_borrow(|m| m.as_ref().and_then(|w| w.upgrade())) else { return };
            let src = main.global::<Theme>();
            session_model::for_each_window(|w| {
                let dst = w.global::<Theme>();
                if dst.get_appearance() != src.get_appearance() {
                    dst.set_appearance(src.get_appearance());
                }
                if dst.get_system_dark() != src.get_system_dark() {
                    dst.set_system_dark(src.get_system_dark());
                }
            });
        });
    });
}

/// The Win32 handle of `win`, once its native window exists.
fn native_handle(win: &ViewerWindow) -> Option<isize> {
    win.window()
        .with_winit_window(|ww| match ww.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
            _ => None,
        })
        .flatten()
}

/// Makes `win` accept dropped files for its session (the native window appears a moment after `show`).
fn register_drop(win: Weak<ViewerWindow>, ctx: Ctx, id: String, tries: u32) {
    if !window::FILE_DROP_SUPPORTED {
        return;
    }
    let Some(w) = win.upgrade() else { return };
    let (drop_ctx, target) = (Arc::clone(&ctx), id.clone());
    let done = native_handle(&w).is_some_and(|hwnd| {
        window::register_hwnd_file_drop(hwnd, false, move |paths, at| {
            // Dropped on the remote picture of a host that takes drops: drag them onto what is there.
            let point = at.and_then(|(x, y)| drop_point::norm_at(&target, x, y));
            if point.is_some() && file_transfer::caps_of(&target).file_drop {
                offer::offer_files_at(&drop_ctx, paths, target.clone(), point);
            } else {
                sender::send_files(&drop_ctx, paths, target.clone(), true);
            }
        })
    });
    if !done && tries < 20 {
        Timer::single_shot(Duration::from_millis(250), move || register_drop(win, ctx, id, tries + 1));
    }
}

/// Binds "open in its own window" on the tab strip, and makes the main window take focus back for its own tab.
pub fn bind(main: &MainWindow, ctx: &Ctx) {
    MAIN.with_borrow_mut(|m| *m = Some(main.as_weak()));
    let (weak, c) = (main.as_weak(), Arc::clone(ctx));
    main.on_detach_session(move |id| {
        if let Some(w) = weak.upgrade() {
            detach(&w, &c, &id);
        }
    });
    // Keyboard goes to the focused session: activating the main window focuses the tab it shows.
    let (weak, c) = (main.as_weak(), Arc::clone(ctx));
    main.window().on_winit_window_event(move |_, event| {
        if matches!(event, WindowEvent::Focused(true))
            && let Some(w) = weak.upgrade()
        {
            let id = w.get_focused_session();
            if !id.is_empty() && !w.get_show_new_session() {
                controller::focus(&c, &id);
            }
        }
        EventResult::Propagate
    });
}

fn detach(main: &MainWindow, ctx: &Ctx, id: &str) {
    if let Some(w) = session_model::window_of(id) {
        let _ = w.show();
        return;
    }
    let Ok(win) = ViewerWindow::new() else { return };
    let (src, dst) = (main.global::<Theme>(), win.global::<Theme>());
    dst.set_appearance(src.get_appearance());
    dst.set_system_dark(src.get_system_dark());
    win.set_system_keys_menu(!privacy::SYSTEM_KEY_HOOK);
    win.set_show_stats(main.get_show_stats());
    super::window_frame::bind_viewer(&win);
    bind_session(&win, ctx, id);
    presenter::track_rendering(win.window(), id);
    let Some(next) = session_model::detach(id, win.clone_strong()) else { return };
    gl_frames::forget(id);
    ctx.viewers.set_detached(id, true);
    if main.get_focused_session() == id {
        main.set_focused_session(next.into());
    }
    logger::info("ui", &format!("Session {id} moved to its own window."));
    // Pulled off the strip with the button still down: the window appears under the cursor and keeps following it.
    let dragging = window::left_button_down().then(window::cursor_pos).flatten();
    if let Some((cx, cy)) = dragging {
        let scale = win.window().scale_factor();
        let at = slint::PhysicalPosition::new(cx - (400.0 * scale) as i32, cy - (16.0 * scale) as i32);
        win.window().set_position(at);
    }
    let _ = win.show();
    window::release_raw_keyboard();
    if dragging.is_some() {
        start_drag(win.as_weak(), 0);
    }
    register_drop(win.as_weak(), Arc::clone(ctx), id.to_string(), 0);
    follow_theme();
    // The new window takes keyboard focus; the registry follows it.
    controller::focus(ctx, id);
}

/// Hands the held mouse button to the new window's title bar (its native window appears a moment after `show`).
fn start_drag(win: Weak<ViewerWindow>, tries: u32) {
    let Some(w) = win.upgrade() else { return };
    match native_handle(&w) {
        Some(hwnd) => window::start_window_drag(hwnd),
        None if tries < 20 => {
            Timer::single_shot(Duration::from_millis(25), move || start_drag(win, tries + 1));
        }
        None => {}
    }
}

/// Returns the session to the tab strip and focuses it.
fn attach(ctx: &Ctx, id: &str) {
    let Some(win) = session_model::attach(id) else { return };
    gl_frames::drop_owner(id);
    ctx.viewers.set_detached(id, false);
    let _ = win.hide();
    logger::info("ui", &format!("Session {id} is back in the tabs."));
    if let Some(main) = MAIN.with_borrow(|m| m.as_ref().and_then(|w| w.upgrade())) {
        main.set_show_new_session(false);
        main.set_focused_session(id.into());
        let _ = main.show();
    }
    controller::focus(ctx, id);
}

/// Defers `attach` until the callback that asked for it has returned (it drops the window running that callback).
fn attach_later(ctx: &Ctx, id: &str) {
    let (ctx, id) = (Arc::clone(ctx), id.to_string());
    let _ = slint::invoke_from_event_loop(move || attach(&ctx, &id));
}

/// Every callback of a session window is the main window's, for its one session.
fn bind_session(win: &ViewerWindow, ctx: &Ctx, id: &str) {
    macro_rules! on {
        ($setter:ident, |$c:ident $(, $arg:ident)*| $body:expr) => {{
            let ctx = Arc::clone(ctx);
            win.$setter(move |$($arg),*| {
                let $c = &ctx;
                $body
            });
        }};
    }
    {
        let (ctx, own) = (Arc::clone(ctx), id.to_string());
        win.on_attach(move || attach_later(&ctx, &own));
    }
    {
        let (ctx, own) = (Arc::clone(ctx), id.to_string());
        win.window().on_close_requested(move || {
            attach_later(&ctx, &own);
            slint::CloseRequestResponse::KeepWindowShown
        });
    }
    {
        // Activated: the keyboard goes to this session.
        let (ctx, own) = (Arc::clone(ctx), id.to_string());
        win.window().on_winit_window_event(move |_, event| {
            if matches!(event, WindowEvent::Moved(_)) {
                watch_drag(&ctx, &own);
            }
            if matches!(event, WindowEvent::Focused(true)) {
                // A new window can bring winit's raw keyboard registration back; Win and Alt+Tab need it gone.
                window::release_raw_keyboard();
                controller::focus(&ctx, &own);
            }
            EventResult::Propagate
        });
    }
    on!(on_close_session, |c, id| {
        callbacks::forget_viewport(&id);
        controller::close(c, &id, None);
    });
    on!(on_set_stats_overlay, |c, on| controller::set_stats_overlay(c, on));
    on!(on_session_activate, |c, id| controller::focus(c, &id));
    on!(on_session_mouse_move, |c, id, x, y| controller::mouse(c, &id, Mouse::Move, x, y));
    on!(on_session_mouse_down, |c, id, x, y, b| controller::mouse(c, &id, Mouse::Down(b), x, y));
    on!(on_session_mouse_up, |c, id, x, y, b| controller::mouse(c, &id, Mouse::Up(b), x, y));
    on!(on_session_mouse_wheel, |c, id, x, y, dx, d| controller::mouse(c, &id, Mouse::Wheel(dx, d), x, y));
    on!(on_session_key_event, |c, id, text, pressed, repeat, ctrl, alt, shift| {
        controller::key_event(c, &id, &text, pressed, repeat, Mods { ctrl, alt, shift });
    });
    on!(on_session_release_keys, |c, id| controller::release_keys(c, &id));
    on!(on_session_frame_rect, |_c, id, x, y, w, h| crate::service::viewer::drop_point::set_rect(&id, [x, y, w, h]));
    on!(on_session_viewport_resized, |c, id, w, h| callbacks::viewport_resized(c, &id, w, h));
    on!(on_select_monitor, |c, id, i| {
        if c.viewers.is_live(&id) {
            controller::select_monitor(c, &id, i);
        }
    });
    on!(on_session_send_files, |c, id| {
        if c.viewers.is_live(&id) {
            controller::pick_and_send_files(c, &id);
        }
    });
    on!(on_session_toggle_mic, |c, id| {
        if c.viewers.is_live(&id) {
            controller::toggle_mic(c, &id);
        }
    });
    on!(on_session_set_host_mic, |c, id, on| {
        if c.viewers.is_live(&id) {
            controller::set_host_mic(c, &id, on);
        }
    });
    on!(on_session_toggle_host_sound, |c, id| {
        if c.viewers.is_live(&id) {
            controller::toggle_host_sound(c, &id);
        }
    });
    on!(on_session_set_privacy, |c, id, mode| {
        if c.viewers.is_live(&id) {
            controller::set_privacy(c, &id, mode);
        }
    });
    on!(on_session_toggle_block_input, |c, id| {
        if c.viewers.is_live(&id) {
            controller::toggle_block_input(c, &id);
        }
    });
    on!(on_session_shortcut, |c, id, name| {
        if c.viewers.is_live(&id) {
            controller::shortcut(c, &id, &name);
        }
    });
    on!(on_session_set_resolution, |c, id, mode| controller::set_resolution(c, &id, mode));
    on!(on_session_set_audio_quality, |c, id, q| controller::set_audio_quality(c, &id, q));
}
