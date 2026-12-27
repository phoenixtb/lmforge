//! System tray management for LMForge — Tauri v2 API.
//!
//! The tray is fully independent of the daemon's lifecycle. The daemon runs
//! as a background service and is NOT coupled to the UI process.
//!
//! Menu items:
//!   "Open LMForge UI" → show + focus the main window.
//!   "Quit LMForge UI" → exit the Tauri shell (daemon keeps running).
//!
//! Left-clicking the tray icon toggles window visibility (show ↔ hide).

use crate::connections::{Connection, LOCAL_ENGINE};
use crate::Seen;
use tauri::{
    image::Image,
    menu::{Menu, MenuEvent, MenuItem},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Manager,
};

// Embedded at compile time.
const ICON_READY: &[u8] = include_bytes!("../icons/tray-ready-32.png");
const ICON_DEGRADED: &[u8] = include_bytes!("../icons/tray-degraded-32.png");
const ICON_ERROR: &[u8] = include_bytes!("../icons/tray-error-32.png");
const ICON_OFFLINE: &[u8] = include_bytes!("../icons/tray-offline-32.png");

/// Set up the system tray. Non-fatal: returns Err on platforms without tray support.
pub fn setup_tray(app: &AppHandle) -> Result<(), Box<dyn std::error::Error>> {
    let open_item = MenuItem::with_id(app, "open", "Open LMForge UI", true, None::<&str>)?;
    let quit_item = MenuItem::with_id(app, "quit", "Quit LMForge UI", true, None::<&str>)?;

    let menu = Menu::with_items(app, &[&open_item, &quit_item])?;
    let icon = Image::from_bytes(ICON_OFFLINE)?;

    let app_menu = app.clone();
    let app_click = app.clone();

    TrayIconBuilder::with_id("lmforge-tray")
        .icon(icon)
        .tooltip("LMForge — checking...")
        .menu(&menu)
        .on_menu_event(move |_app, event: MenuEvent| {
            match event.id.as_ref() {
                "open" => {
                    if let Some(win) = app_menu.get_webview_window("main") {
                        let _ = win.show();
                        let _ = win.set_focus();
                    }
                }
                "quit" => {
                    // Exit the Tauri UI process only — the daemon keeps running.
                    app_menu.exit(0);
                }
                _ => {}
            }
        })
        .on_tray_icon_event(move |_tray, event: TrayIconEvent| {
            // Left-click toggles window visibility.
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                if let Some(win) = app_click.get_webview_window("main") {
                    let visible = win.is_visible().unwrap_or(false);
                    if visible {
                        let _ = win.hide();
                    } else {
                        let _ = win.show();
                        let _ = win.set_focus();
                    }
                }
            }
        })
        .build(app)?;

    Ok(())
}

/// Show what the last look at the engine found.
pub fn show(app: &AppHandle, connection: &Connection, seen: &Seen) {
    let look = appearance(connection, seen);
    let (Some(tray), Some((icon, tooltip))) = (app.tray_by_id("lmforge-tray"), look) else {
        return;
    };
    if let Ok(icon) = Image::from_bytes(icon) {
        let _ = tray.set_icon(Some(icon));
    }
    let _ = tray.set_tooltip(Some(&tooltip));
}

/// Icon and tooltip; `None` keeps the ones shown.
fn appearance(connection: &Connection, seen: &Seen) -> Option<(&'static [u8], String)> {
    let (icon, text) = match seen {
        Seen::NoStatus => return None,
        Seen::Refused => (ICON_DEGRADED, "Access refused".to_string()),
        Seen::Unreachable => (ICON_OFFLINE, "Offline".to_string()),
        Seen::Status(status) => status_appearance(status),
    };
    let app = if connection.address == LOCAL_ENGINE {
        "LMForge".to_string()
    } else {
        format!("LMForge on {}", connection.name)
    };
    Some((icon, format!("{app} — {text}")))
}

fn status_appearance(status: &serde_json::Value) -> (&'static [u8], String) {
    let loaded = status["running_models"].as_array().map_or(0, Vec::len);
    match status["overall_status"].as_str() {
        Some("ready") if loaded == 0 => (ICON_READY, "Ready".to_string()),
        Some("ready") if loaded == 1 => (ICON_READY, "1 model loaded".to_string()),
        Some("ready") => (ICON_READY, format!("{loaded} models loaded")),
        Some("starting") => (ICON_OFFLINE, "Starting…".to_string()),
        Some("degraded") => (ICON_DEGRADED, "Degraded".to_string()),
        Some("error") => (ICON_ERROR, "Error".to_string()),
        _ => (ICON_OFFLINE, "Offline".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn at(address: &str) -> Connection {
        Connection {
            name: "gpu box".into(),
            address: address.into(),
        }
    }

    fn tooltip(seen: Seen) -> Option<String> {
        appearance(&at(LOCAL_ENGINE), &seen).map(|(_, text)| text)
    }

    fn status(overall: &str, models: serde_json::Value) -> Seen {
        Seen::Status(json!({ "overall_status": overall, "running_models": models }))
    }

    #[test]
    fn the_tooltip_counts_the_loaded_models() {
        let text = |models| tooltip(status("ready", models)).unwrap();
        assert_eq!(text(json!([])), "LMForge — Ready");
        assert_eq!(text(json!([{}])), "LMForge — 1 model loaded");
        assert_eq!(text(json!([{}, {}])), "LMForge — 2 models loaded");
    }

    #[test]
    fn a_refused_status_is_not_shown_as_offline() {
        assert_eq!(tooltip(Seen::Refused).unwrap(), "LMForge — Access refused");
        assert_eq!(tooltip(Seen::Unreachable).unwrap(), "LMForge — Offline");
        assert_eq!(tooltip(Seen::NoStatus), None);
    }

    #[test]
    fn the_tooltip_names_an_engine_on_another_machine() {
        let (_, text) = appearance(&at("http://gpu:11430"), &Seen::Unreachable).unwrap();
        assert_eq!(text, "LMForge on gpu box — Offline");
    }
}
