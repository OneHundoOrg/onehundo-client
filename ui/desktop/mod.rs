pub mod app;
pub mod auth;
pub mod backend;
pub mod profile_cache;
pub mod release_signature;
pub mod theme;
pub mod tray;
pub mod trust_view;
pub mod updater;

use app::{OneHundoApp, OneHundoWindow};
use backend::DesktopBackend;
use eframe::egui;
use theme::load_app_icon;
use tray::{CloseAction, TrayOutcome};
use updater::Updater;

/// Runs the app until it quits. The app and its tray icon outlive the window: closing the window to
/// the tray destroys it, and "Open OneHundo" makes a new one. Hiding it instead isn't possible on
/// Wayland, which has no such request (winit's `set_visible` does nothing there).
pub fn launch_desktop_gui(start_minimized: bool) -> Result<(), String> {
    let backend = DesktopBackend::connect_or_start_embedded()?;
    let updater = Updater::for_this_app();
    let mut app = OneHundoApp::new(backend, updater.clone(), start_minimized);

    let result = run_until_quit(&mut app, start_minimized);
    // Stops the embedded daemon and drops its lock, so a new version can take it.
    app.shutdown();
    result?;
    if app.restart_requested() {
        updater.relaunch()?;
    }
    Ok(())
}

fn run_until_quit(app: &mut OneHundoApp, start_minimized: bool) -> Result<(), String> {
    let mut in_tray = start_minimized;
    loop {
        if in_tray && app.wait_in_tray() == TrayOutcome::Quit {
            return Ok(());
        }
        run_window(app)?;
        if app.window_closed() == CloseAction::Exit {
            return Ok(());
        }
        in_tray = true;
    }
}

/// Opens the window and returns once it is closed.
fn run_window(app: &mut OneHundoApp) -> Result<(), String> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("OneHundo")
        .with_inner_size([860.0, 620.0])
        .with_min_inner_size([680.0, 480.0])
        .with_decorations(false);

    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "OneHundo",
        options,
        Box::new(move |cc| Ok(Box::new(OneHundoWindow::open(app, cc)))),
    )
    .map_err(|e| format!("Failed launching OneHundo desktop window: {}", e))
}
