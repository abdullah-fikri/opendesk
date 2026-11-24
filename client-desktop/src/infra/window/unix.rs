//! Window helpers outside Windows: Slint shows and hides the window itself, there is no native drop target,
//! and files are chosen with the desktop's own dialog (`zenity` on GNOME-like desktops, `kdialog` on KDE).

use std::path::PathBuf;
use std::process::Command;

use crate::infra::logger;

/// No cursor query outside Windows.
pub fn cursor_pos() -> Option<(i32, i32)> {
    None
}

/// No button query outside Windows.
pub fn left_button_down() -> bool {
    false
}

/// The window manager moves windows by their own frame.
pub fn start_window_drag(_hwnd: isize) {}

/// No raw keyboard registration to drop outside Windows.
pub fn release_raw_keyboard() {}

/// No native drop target outside Windows (see [`super::FILE_DROP_SUPPORTED`]).
pub fn register_hwnd_file_drop<F>(_hwnd: isize, _hide_on_close: bool, _callback: F) -> bool
where
    F: Fn(Vec<PathBuf>, Option<(i32, i32)>) + Send + Sync + 'static,
{
    false
}

/// Slint hides the window (see [`super::NATIVE_HIDE`]); nothing to do natively.
pub fn hide_window_by_title(_window_title: &str) {}

/// Only used to keep EcoQoS off while the window is open, which exists on Windows only.
pub fn is_window_shown(_window_title: &str) -> bool {
    false
}

/// No native drop target outside Windows (see [`super::FILE_DROP_SUPPORTED`]).
pub fn register_window_file_drop<F>(_window_title: &str, _callback: F) -> bool
where
    F: Fn(Vec<PathBuf>, Option<(i32, i32)>) + Send + Sync + 'static,
{
    false
}

/// Window class of the focused window, for diagnostics; X11 has no cheap equivalent here.
pub fn foreground_class() -> String {
    String::new()
}

/// Title of the focused window; X11 has no cheap equivalent here.
pub fn foreground_title() -> String {
    String::new()
}

/// Shows a multi-select "Choose Files to Send" dialog; empty when cancelled or when no dialog tool exists.
pub fn pick_files_dialog() -> Vec<PathBuf> {
    let attempts: [(&str, &[&str]); 2] = [
        ("zenity", &["--file-selection", "--multiple", "--separator=\n", "--title=Choose Files to Send"]),
        ("kdialog", &["--getopenfilename", "--multiple", "--separate-output", ".", "--title", "Choose Files to Send"]),
    ];
    for (tool, args) in attempts {
        match Command::new(tool).args(args).output() {
            Ok(out) => {
                // Exit code 1 = cancelled.
                return String::from_utf8_lossy(&out.stdout)
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(PathBuf::from)
                    .collect();
            }
            Err(_) => continue,
        }
    }
    logger::warn("window", "No file dialog found: install zenity or kdialog to pick files to send.");
    Vec::new()
}
