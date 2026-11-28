//! System tray integration: closing the main window hides it to the tray and
//! the client keeps running in the background until "Quit" is chosen.

use std::sync::atomic::{AtomicBool, Ordering};

use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager, Runtime, WebviewWindow, WindowEvent};
use tracing::warn;

const MAIN_WINDOW: &str = "main";
const TRAY_ID: &str = "arcadestr-tray";
const MENU_OPEN: &str = "tray-open";
const MENU_QUIT: &str = "tray-quit";

/// Whether a tray icon exists. Without one, hiding the window would leave the
/// user no way back, so closing falls through to a normal exit.
#[derive(Default)]
pub(crate) struct TrayState {
    available: AtomicBool,
}

impl TrayState {
    fn is_available(&self) -> bool {
        self.available.load(Ordering::Acquire)
    }
}

/// Builds the tray icon. Failure is logged, not fatal: the app then behaves as
/// a regular window that exits on close.
pub(crate) fn install<R: Runtime>(app: &AppHandle<R>) {
    app.manage(TrayState::default());
    match build(app) {
        Ok(()) => app
            .state::<TrayState>()
            .available
            .store(true, Ordering::Release),
        Err(error) => warn!(%error, "system tray unavailable; closing the window will quit"),
    }
}

fn build<R: Runtime>(app: &AppHandle<R>) -> tauri::Result<()> {
    let open = MenuItem::with_id(app, MENU_OPEN, "Open Arcadestr", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, MENU_QUIT, "Quit Arcadestr", true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &quit])?;

    let mut builder = TrayIconBuilder::with_id(TRAY_ID)
        .tooltip("Arcadestr")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            MENU_OPEN => show_main(app),
            MENU_QUIT => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main(tray.app_handle());
            }
        });
    if let Some(icon) = app.default_window_icon() {
        builder = builder.icon(icon.clone());
    }
    builder.build(app)?;
    Ok(())
}

/// Restores, shows and focuses the main window.
pub(crate) fn show_main<R: Runtime>(app: &AppHandle<R>) {
    let Some(window) = app.get_webview_window(MAIN_WINDOW) else {
        warn!("main window not found; cannot restore from tray");
        return;
    };
    reveal(&window);
}

fn reveal<R: Runtime>(window: &WebviewWindow<R>) {
    if let Err(error) = window.unminimize() {
        warn!(%error, "failed to unminimize main window");
    }
    if let Err(error) = window.show() {
        warn!(%error, "failed to show main window");
    }
    if let Err(error) = window.set_focus() {
        warn!(%error, "failed to focus main window");
    }
}

/// Hides the main window instead of closing it while a tray icon exists.
pub(crate) fn on_window_event<R: Runtime>(window: &tauri::Window<R>, event: &WindowEvent) {
    let WindowEvent::CloseRequested { api, .. } = event else {
        return;
    };
    if window.label() != MAIN_WINDOW || !tray_available(window.app_handle()) {
        return;
    }
    api.prevent_close();
    if let Err(error) = window.hide() {
        warn!(%error, "failed to hide main window to tray");
    }
}

/// True when an exit request with no explicit code (last window gone) should
/// be ignored so the client keeps running in the tray.
pub(crate) fn keep_running<R: Runtime>(app: &AppHandle<R>, code: Option<i32>) -> bool {
    code.is_none() && tray_available(app)
}

fn tray_available<R: Runtime>(app: &AppHandle<R>) -> bool {
    app.try_state::<TrayState>()
        .is_some_and(|state| state.is_available())
}
