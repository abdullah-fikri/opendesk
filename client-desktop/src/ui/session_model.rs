//! The `sessions` model of the main window: one row per viewer session, updated in place. A session dragged
//! out of the tab strip keeps its row in its own window (`detach`).
//! UI thread only (Slint models are not `Send`).

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use slint::{Model, ModelRc, VecModel};

use slint::ComponentHandle;

use super::{MainWindow, SessionView, ViewerWindow};

/// Status line of a session that has not shown its first frame yet.
pub const CONNECTING: &str = "Connecting...";

/// A session shown in a window of its own: that window and the row it shows.
struct Detached {
    window: ViewerWindow,
    row: SessionView,
}

thread_local! {
    static MODEL: RefCell<Option<Rc<VecModel<SessionView>>>> = const { RefCell::new(None) };
    /// Sessions out of the tab strip, by session ID. Their rows are not in `MODEL`.
    static DETACHED: RefCell<HashMap<String, Detached>> = RefCell::new(HashMap::new());
}

/// Installs an empty model on the window. Call once, on the UI thread.
pub fn install(window: &MainWindow) {
    let model = Rc::new(VecModel::<SessionView>::default());
    window.set_sessions(ModelRc::from(Rc::clone(&model)));
    MODEL.with(|m| *m.borrow_mut() = Some(model));
}

fn with_model<R>(f: impl FnOnce(&VecModel<SessionView>) -> R) -> Option<R> {
    MODEL.with(|m| m.borrow().as_ref().map(|model| f(model)))
}

/// Updates one row in place. Returns false if the session has no row.
pub fn update(id: &str, f: impl FnOnce(&mut SessionView)) -> bool {
    let mut f = Some(f);
    let in_window = DETACHED.with_borrow_mut(|d| {
        d.get_mut(id).map(|det| {
            if let Some(f) = f.take() {
                f(&mut det.row);
            }
            det.window.set_s(det.row.clone());
        })
    });
    if in_window.is_some() {
        return true;
    }
    with_model(|m| {
        for i in 0..m.row_count() {
            if let Some(mut row) = m.row_data(i).filter(|r| r.id == id) {
                if let Some(f) = f.take() {
                    f(&mut row);
                }
                m.set_row_data(i, row);
                return true;
            }
        }
        false
    })
    .unwrap_or(false)
}

/// Adds a row for `id` unless one exists.
pub fn ensure(id: &str, title: String, subtitle: String, resolution_mode: i32, audio_quality: i32) {
    with_model(|m| {
        if m.iter().any(|r| r.id == id) {
            return;
        }
        m.push(SessionView {
            id: id.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            connecting: true,
            cursor: 1,
            path: "Relay".into(),
            status: CONNECTING.into(),
            resolution_mode,
            audio_quality,
            ..Default::default()
        });
    });
}

/// Removes the row of `id` (and closes its own window, if it has one).
pub fn remove(id: &str) {
    if let Some(det) = DETACHED.with_borrow_mut(|d| d.remove(id)) {
        let _ = det.window.hide();
        return;
    }
    with_model(|m| {
        if let Some(i) = m.iter().position(|r| r.id == id) {
            m.remove(i);
        }
    });
}

/// Removes every row.
pub fn clear() {
    for (_, det) in DETACHED.with_borrow_mut(std::mem::take) {
        let _ = det.window.hide();
    }
    with_model(|m| m.set_vec(Vec::new()));
}

/// True when no session row exists.
pub fn is_empty() -> bool {
    with_model(|m| m.row_count() == 0).unwrap_or(true) && DETACHED.with_borrow(|d| d.is_empty())
}

/// True while `id` is shown in a window of its own.
pub fn is_detached(id: &str) -> bool {
    DETACHED.with_borrow(|d| d.contains_key(id))
}

/// Moves the row of `id` out of the tab strip into `window`. Returns the ID of the tab to show instead (empty:
/// none left), or None if `id` has no tab row.
pub fn detach(id: &str, window: ViewerWindow) -> Option<String> {
    let (row, next) = with_model(|m| {
        let i = m.iter().position(|r| r.id == id)?;
        let row = m.remove(i);
        let next = m.row_data(i).or_else(|| m.row_data(i.wrapping_sub(1))).map(|r| r.id.to_string());
        Some((row, next.unwrap_or_default()))
    })??;
    window.set_s(row.clone());
    DETACHED.with_borrow_mut(|d| d.insert(id.to_string(), Detached { window, row }));
    Some(next)
}

/// Puts the row of a windowed session back among the tabs (the window is dropped). Returns its ID if it had one.
pub fn attach(id: &str) -> Option<ViewerWindow> {
    let det = DETACHED.with_borrow_mut(|d| d.remove(id))?;
    with_model(|m| m.push(det.row));
    Some(det.window)
}

/// Calls `f` on every session window.
pub fn for_each_window(mut f: impl FnMut(&ViewerWindow)) {
    DETACHED.with_borrow(|d| d.values().for_each(|det| f(&det.window)));
}

/// The window of a detached session.
pub fn window_of(id: &str) -> Option<ViewerWindow> {
    DETACHED.with_borrow(|d| d.get(id).map(|det| det.window.clone_strong()))
}
