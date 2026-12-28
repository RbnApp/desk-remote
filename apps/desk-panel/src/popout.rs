//! A tab in its own window, and the question asked before quitting with a transfer running.
//!
//! Closing a separate window never ends its connection: the main window is told and takes the
//! tab back.

use crate::commands::AppState;
use std::sync::atomic::{AtomicBool, Ordering};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder, Window, WindowEvent};

const PREFIX: &str = "popout-";
const SIZE: (f64, f64) = (1100.0, 720.0);
const MIN_SIZE: (f64, f64) = (640.0, 420.0);

/// The main window reports here whether a file transfer is running.
static TRANSFER_BUSY: AtomicBool = AtomicBool::new(false);

/// Window label of a PC; labels allow only a few punctuation marks.
fn label(pc_id: &str) -> String {
    let safe: String = pc_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("{PREFIX}{safe}")
}

/// Opens the separate window of `pc_id`, or brings the open one to the front.
///
/// Async on purpose: creating a window from a synchronous command deadlocks on Windows.
#[tauri::command]
pub async fn popout_open(app: AppHandle, pc_id: String, title: String) -> Result<String, String> {
    let label = label(&pc_id);
    if let Some(open) = app.get_webview_window(&label) {
        let _ = open.unminimize();
        open.set_focus().map_err(|e| e.to_string())?;
        return Ok(label);
    }
    let id = serde_json::to_string(&pc_id).map_err(|e| e.to_string())?;
    WebviewWindowBuilder::new(&app, label.as_str(), WebviewUrl::App("index.html".into()))
        .title(title)
        .inner_size(SIZE.0, SIZE.1)
        .min_inner_size(MIN_SIZE.0, MIN_SIZE.1)
        .initialization_script(format!("window.__POPOUT__ = {id};"))
        .build()
        .map(|_| label)
        .map_err(|e| e.to_string())
}

/// Closes the separate window of `pc_id`, if there is one.
pub fn close(app: &AppHandle, pc_id: &str) {
    if let Some(window) = app.get_webview_window(&label(pc_id)) {
        let _ = window.destroy();
    }
}

#[tauri::command]
pub fn set_transfer_busy(busy: bool) {
    TRANSFER_BUSY.store(busy, Ordering::SeqCst);
}

/// "Quit anyway" in the question below.
#[tauri::command]
pub fn app_quit(app: AppHandle) {
    app.exit(0);
}

/// Window event hook: the main window closing ends the panel (asking first while a file
/// transfers); a separate window closing returns its tab.
pub fn watcher(window: &Window, event: &WindowEvent) {
    let app = window.app_handle();
    let main = window.label() == "main";
    match event {
        WindowEvent::CloseRequested { api, .. } if main => {
            if TRANSFER_BUSY.load(Ordering::SeqCst) {
                api.prevent_close();
                let _ = app.emit_to("main", "quit-asked", ());
                return;
            }
            for (label, other) in app.webview_windows() {
                if label.starts_with(PREFIX) {
                    let _ = other.destroy();
                }
            }
        }
        WindowEvent::Destroyed if !main && window.label().starts_with(PREFIX) => {
            // A closed window cannot give the keyboard back itself.
            if let Some(state) = app.try_state::<AppState>() {
                *state
                    .key_grab
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            }
            let _ = app.emit_to("main", "popout-closed", window.label());
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn label_keeps_only_safe_characters() {
        assert_eq!(super::label("ab-1.2:x"), "popout-ab_1_2_x");
    }
}
