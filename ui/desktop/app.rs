use crate::core::types::ProgressionMode;
use crate::diagnostics::{GameHealthSnapshot, LibraryGameProgress};
use crate::ui::desktop::auth::{open_in_browser, start_browser_auth, PendingBrowserAuth};
use crate::ui::desktop::backend::{BackendActionResult, DesktopBackend};
use crate::ui::desktop::profile_cache::{format_unlock_date, ProfileSummary};
use crate::ui::desktop::theme::{
    apply_grid_theme, display_font, empty_state, grid_card, muted_label, primary_button,
    progress_bar, secondary_button, section_heading, semibold_font, status_badge, subtle_button,
    toggle_switch, wordmark_square, ERROR, INK, INK_2, INK_3, LINE, LINE_STRONG, PAPER,
    SURFACE, SURFACE_2, WARNING,
};
use crate::ui::desktop::tray::{
    spawn_platform_tray, CloseAction, TrayCommand, TrayHandle, TrayModel, TrayOutcome,
};
use crate::ui::desktop::trust_view::UnlockTrust;
use crate::ui::desktop::updater::{Activity, UpdateSettings, UpdateStatus, Updater, DOWNLOADS_URL};
use eframe::egui::{self, Align, CornerRadius, Margin, RichText, ScrollArea, Stroke, Vec2};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    Profile,
    Library,
    Account,
}

/// How long the app stays in the tray without a tray icon before it shows its window instead. Long
/// enough for a panel that starts after us at login, or restarts.
const NO_TRAY_GRACE: Duration = Duration::from_secs(15);

/// The app's state. It outlives its window (`OneHundoWindow`), which comes and goes.
pub struct OneHundoApp {
    backend: Option<Arc<DesktopBackend>>,
    snapshot: Option<GameHealthSnapshot>,
    snapshot_error: Option<String>,
    last_refresh: Instant,
    tab: Tab,
    banner: Option<(BackendActionResult, Instant)>,

    // Tray & window visibility state
    tray_model: TrayModel,
    tray_rx: Receiver<TrayCommand>,
    tray_handle: Option<Arc<TrayHandle>>,
    tray_ctx_holder: Arc<Mutex<Option<egui::Context>>>,
    tray_stop: Arc<AtomicBool>,
    tray_thread: Option<JoinHandle<()>>,

    // Library / folders state
    selected_game_for_folder: String, // "" => Auto-detect
    library_filter: String,
    folder_picker_rx: Option<Receiver<Option<PathBuf>>>,

    // Account / OAuth state
    pending_auth: Option<PendingBrowserAuth>,
    show_manual_key: bool,
    manual_api_key: String,
    launch_at_login: bool,

    // Recent unlocks from GET /v1/profile (cached offline; falls back to local trophy_state)
    profile_summary: Option<ProfileSummary>,
    profile_rx: Option<Receiver<Result<ProfileSummary, String>>>,
    last_profile_fetch: Instant,

    test_notification_rx: Option<Receiver<Result<String, String>>>,

    // In-app updates
    updater: Updater,
    update_thread: Option<JoinHandle<()>>,
    restart: bool,
    dismissed_update: Option<String>,
}

impl OneHundoApp {
    pub fn new(
        backend: DesktopBackend,
        updater: Updater,
        start_minimized: bool,
    ) -> Self {
        let backend = Arc::new(backend);
        let snapshot = backend.fetch_snapshot().ok();
        let paused = snapshot.as_ref().map(|s| s.tracking_paused).unwrap_or(false);
        let signed_in = snapshot.as_ref().map(|s| s.account_signed_in).unwrap_or(false);
        let launch_at_login = backend.is_launch_at_login();
        let (active_label, active_detail, active_trust) = snapshot
            .as_ref()
            .map(Self::extract_active_tray_info)
            .unwrap_or((None, None, None));

        let (tray_tx, tray_rx) = mpsc::channel();
        let mut tray_model = TrayModel::new(paused, signed_in, launch_at_login, !start_minimized);
        tray_model.sync_state(paused, signed_in, launch_at_login, active_label, active_detail, active_trust);
        let tray_ctx_holder = Arc::new(Mutex::new(None));
        let tray_handle = spawn_platform_tray(
            tray_model.clone(),
            tray_tx,
            Arc::clone(&tray_ctx_holder),
        )
        .map(Arc::new);

        let tray_stop = Arc::new(AtomicBool::new(false));
        let tray_thread = tray_handle.as_ref().and_then(|handle| {
            let stop_flag = Arc::clone(&tray_stop);
            let bg_backend = Arc::clone(&backend);
            let bg_handle = Arc::clone(handle);
            let bg_ctx = Arc::clone(&tray_ctx_holder);
            let mut tracked = tray_model.clone();
            let bg_updater = updater.clone();
            std::thread::Builder::new()
                .name("onehundo-tray-sync".to_string())
                .spawn(move || {
                    while !stop_flag.load(Ordering::Relaxed) {
                        for _ in 0..6 {
                            std::thread::sleep(Duration::from_millis(250));
                            if stop_flag.load(Ordering::Relaxed) {
                                return;
                            }
                        }
                        if let Ok(snap) = bg_backend.fetch_snapshot() {
                            let (label, detail, trust) = Self::extract_active_tray_info(&snap);
                            let launch = bg_backend.is_launch_at_login();
                            let update_label = Self::tray_update_label(&bg_updater);
                            let changed = tracked.update_label != update_label
                                || tracked.paused != snap.tracking_paused
                                || tracked.signed_in != snap.account_signed_in
                                || tracked.launch_at_login != launch
                                || tracked.active_game_label != label
                                || tracked.active_tracking_detail != detail
                                || tracked.active_trust != trust;
                            if changed {
                                tracked.sync_state(
                                    snap.tracking_paused,
                                    snap.account_signed_in,
                                    launch,
                                    label,
                                    detail,
                                    trust,
                                );
                                tracked.update_label = update_label;
                                bg_handle.update(&tracked);
                                wake_window(&bg_ctx);
                            }
                        }
                    }
                })
                .ok()
        });

        let update_thread = {
            let (updater, stop) = (updater.clone(), Arc::clone(&tray_stop));
            let ctx = Arc::clone(&tray_ctx_holder);
            std::thread::Builder::new()
                .name("onehundo-updates".to_string())
                .spawn(move || updater.run_automatic(&stop, || wake_window(&ctx)))
                .ok()
        };

        let cached_profile = backend.cached_profile();
        Self {
            backend: Some(backend),
            snapshot,
            snapshot_error: None,
            last_refresh: Instant::now() - Duration::from_secs(10),
            tab: Tab::Profile,
            banner: None,
            tray_model,
            tray_rx,
            tray_handle,
            tray_ctx_holder,
            tray_stop,
            tray_thread,
            selected_game_for_folder: String::new(),
            library_filter: String::new(),
            folder_picker_rx: None,
            pending_auth: None,
            show_manual_key: false,
            manual_api_key: String::new(),
            launch_at_login,
            profile_summary: cached_profile,
            profile_rx: None,
            last_profile_fetch: Instant::now() - Duration::from_secs(300),
            test_notification_rx: None,
            updater,
            update_thread,
            restart: false,
            dismissed_update: None,
        }
    }

    /// The tray's update entry, shown only when the player has something to do.
    fn tray_update_label(updater: &Updater) -> Option<String> {
        let status = updater.status();
        if status.activity == Activity::Installing {
            return None;
        }
        match (status.available, status.installed) {
            (Some(release), _) => Some(format!("Update to {}…", release.version)),
            (None, Some(_)) => Some("Restart to update…".to_string()),
            (None, None) => None,
        }
    }

    fn start_install(&self, ctx: &egui::Context) {
        let ctx = ctx.clone();
        self.updater.install_in_background(move || ctx.request_repaint());
    }

    fn save_update_settings(&mut self, settings: UpdateSettings) {
        if let Err(e) = self.updater.set_settings(settings) {
            self.set_banner(e, true);
        }
    }

    /// Closes as Quit does; `launch_desktop_gui` starts the new version once this one is shut down.
    fn restart_to_update(&mut self, ctx: &egui::Context) {
        self.restart = true;
        self.tray_model.handle_quit_requested();
        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    }

    fn set_banner(&mut self, message: impl Into<String>, is_error: bool) {
        self.banner = Some((
            BackendActionResult {
                message: message.into(),
                is_error,
            },
            Instant::now(),
        ));
    }

    /// Title, detail and unlock trust of the game the tray shows.
    pub fn extract_active_tray_info(snap: &GameHealthSnapshot) -> (Option<String>, Option<String>, Option<UnlockTrust>) {
        if snap.tracking_paused {
            return (None, None, None);
        }
        if let Some(target) = snap.active_trackings.first() {
            return (
                Some(target.game_title.clone()),
                Some(format!("{} · {}", target.source, target.detail)),
                Some(UnlockTrust::for_game(snap, &target.canonical_game_id)),
            );
        }
        if let Some(game) = Self::active_game_from_snapshot(snap) {
            let trust = UnlockTrust::for_game(snap, &game.canonical_game_id);
            return (Some(game.title), Some(game.edition_or_pack), Some(trust));
        }
        (None, None, None)
    }

    fn refresh_snapshot(&mut self) {
        let Some(ref backend) = self.backend else {
            return;
        };
        match backend.fetch_snapshot() {
            Ok(snap) => {
                let (active_label, active_detail, active_trust) = Self::extract_active_tray_info(&snap);
                self.tray_model.update_label = Self::tray_update_label(&self.updater);
                self.tray_model.sync_state(
                    snap.tracking_paused,
                    snap.account_signed_in,
                    self.launch_at_login,
                    active_label,
                    active_detail,
                    active_trust,
                );
                if let Some(ref handle) = self.tray_handle {
                    handle.update(&self.tray_model);
                }
                self.snapshot = Some(snap);
                self.snapshot_error = None;
            }
            Err(err) => {
                self.snapshot_error = Some(err);
            }
        }
        self.last_refresh = Instant::now();
    }

    fn active_game_from_snapshot(snap: &GameHealthSnapshot) -> Option<LibraryGameProgress> {
        if snap.tracking_paused {
            return None;
        }
        if let Some(active) = snap.library_games.iter().find(|g| g.active) {
            return Some(active.clone());
        }
        if let Some(target) = snap.active_trackings.first() {
            return Some(LibraryGameProgress {
                canonical_game_id: target.canonical_game_id.clone(),
                pack_id: target.pack_id.clone(),
                title: target.game_title.clone(),
                mapped_oap_edition: None,
                unlocked_count: target.unlocked_count,
                total_achievements: target.total_achievements,
                completion_percent: target.completion_percent,
                active: true,
                edition_or_pack: target.edition_or_pack.clone(),
            });
        }
        if let Some(sess) = snap.sessions.iter().find(|s| s.active) {
            if let Some(lib) = snap
                .library_games
                .iter()
                .find(|g| g.canonical_game_id == sess.canonical_game_id)
            {
                return Some(lib.clone());
            }
            return Some(LibraryGameProgress {
                canonical_game_id: sess.canonical_game_id.clone(),
                pack_id: sess
                    .matched_pack_id
                    .clone()
                    .unwrap_or_else(|| sess.producer_id.clone()),
                title: sess.canonical_game_id.clone(),
                mapped_oap_edition: None,
                unlocked_count: 0,
                total_achievements: 0,
                completion_percent: 0,
                active: true,
                edition_or_pack: sess
                    .matched_pack_id
                    .clone()
                    .unwrap_or_else(|| sess.producer_id.clone()),
            });
        }
        if let Some(lg) = snap.launcher_games.iter().find(|g| g.active) {
            return Some(LibraryGameProgress {
                canonical_game_id: lg.canonical_game_id.clone(),
                pack_id: lg
                    .pack_id
                    .clone()
                    .unwrap_or_else(|| lg.launcher.clone()),
                title: lg
                    .game_title
                    .clone()
                    .unwrap_or_else(|| lg.canonical_game_id.clone()),
                mapped_oap_edition: None,
                unlocked_count: lg.unlocked_count,
                total_achievements: lg.total_achievements,
                completion_percent: lg.completion_percent,
                active: true,
                edition_or_pack: lg
                    .pack_id
                    .clone()
                    .unwrap_or_else(|| lg.launcher.clone()),
            });
        }
        None
    }

    fn toggle_pause(&mut self) {
        let next_paused = !self
            .snapshot
            .as_ref()
            .map(|s| s.tracking_paused)
            .unwrap_or(self.tray_model.paused);
        let res = self
            .backend
            .as_ref()
            .map(|b| b.set_tracking_paused(next_paused));
        match res {
            Some(Ok(actual)) => {
                self.set_banner(
                    if actual {
                        "Tracking paused"
                    } else {
                        "Tracking resumed"
                    },
                    false,
                );
                self.refresh_snapshot();
            }
            Some(Err(e)) => self.set_banner(e, true),
            None => {}
        }
    }

    fn toggle_launch_at_login(&mut self, target: Option<bool>) {
        let desired = target.unwrap_or(!self.launch_at_login);
        let res = self.backend.as_ref().map(|b| b.set_launch_at_login(desired));
        match res {
            Some(Ok(actual)) => {
                self.launch_at_login = actual;
                self.set_banner(
                    if actual {
                        "OneHundo will launch automatically at login"
                    } else {
                        "Launch at login disabled"
                    },
                    false,
                );
                self.refresh_snapshot();
            }
            Some(Err(e)) => self.set_banner(e, true),
            None => {}
        }
    }

    fn tray_shown(&self) -> bool {
        self.tray_handle.as_ref().is_some_and(|tray| tray.is_shown())
    }

    /// Carries out the tray commands that mean the same with and without a window, and returns
    /// what else was asked for.
    fn handle_tray_command(&mut self, cmd: TrayCommand) -> Option<TrayOutcome> {
        match cmd {
            TrayCommand::OpenWindow | TrayCommand::OpenUpdates => {
                if cmd == TrayCommand::OpenUpdates {
                    self.tab = Tab::Account;
                }
                self.tray_model.handle_open_requested();
                Some(TrayOutcome::OpenWindow)
            }
            TrayCommand::TogglePause => {
                self.toggle_pause();
                None
            }
            TrayCommand::ToggleLaunchAtLogin => {
                self.toggle_launch_at_login(None);
                None
            }
            TrayCommand::Quit => {
                self.tray_model.handle_quit_requested();
                Some(TrayOutcome::Quit)
            }
        }
    }

    /// Waits, with no window open, until the player opens it again or quits. If there is no tray
    /// to do either from, the window opens by itself.
    pub fn wait_in_tray(&mut self) -> TrayOutcome {
        let mut tray_missing_since: Option<Instant> = None;
        loop {
            match self.tray_rx.recv_timeout(Duration::from_millis(250)) {
                Ok(cmd) => {
                    if let Some(outcome) = self.handle_tray_command(cmd) {
                        return outcome;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                // The tray could not be started, or ended.
                Err(RecvTimeoutError::Disconnected) => return TrayOutcome::OpenWindow,
            }
            self.poll_async();
            if self.tray_shown() {
                tray_missing_since = None;
            } else if tray_missing_since.get_or_insert_with(Instant::now).elapsed() >= NO_TRAY_GRACE {
                self.tray_model.handle_open_requested();
                return TrayOutcome::OpenWindow;
            }
        }
    }

    /// The window is gone; decides whether the app stays in the tray.
    pub fn window_closed(&mut self) -> CloseAction {
        *self.tray_ctx_holder.lock().unwrap() = None;
        let action = self.tray_model.handle_window_close_requested(self.tray_shown());
        if let Some(ref handle) = self.tray_handle {
            handle.update(&self.tray_model);
        }
        action
    }

    pub fn restart_requested(&self) -> bool {
        self.restart
    }

    /// Stops the background threads and the embedded daemon, and drops the daemon's lock.
    pub fn shutdown(&mut self) {
        self.tray_stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.tray_thread.take() {
            let _ = t.join();
        }
        // Not joined: a check or download in progress would hold up quitting for its whole timeout.
        drop(self.update_thread.take());
        if let Some(backend) = self.backend.take() {
            backend.shutdown();
        }
    }

    fn start_test_notification(&mut self) {
        let Some(job) = self.backend.as_ref().map(|b| b.test_notification_job()) else {
            return;
        };
        let (tx, rx) = mpsc::channel();
        let ctx = Arc::clone(&self.tray_ctx_holder);
        let spawned = std::thread::Builder::new()
            .name("onehundo-test-notify".to_string())
            .spawn(move || {
                let _ = tx.send(job());
                wake_window(&ctx);
            });
        match spawned {
            Ok(_) => self.test_notification_rx = Some(rx),
            Err(e) => self.set_banner(format!("Test notification failed: {}", e), true),
        }
    }

    fn begin_sign_in(&mut self) {
        let Some(ref backend) = self.backend else {
            return;
        };
        let url = backend.platform_url(self.snapshot.as_ref());
        match start_browser_auth(&url, backend.device_name()) {
            Ok(pending) => self.pending_auth = Some(pending),
            Err(err) => self.set_banner(err, true),
        }
    }

    /// Collects the results of work done off this thread; runs with and without a window.
    fn poll_async(&mut self) {
        if let Some(ref rx) = self.test_notification_rx {
            let result = match rx.try_recv() {
                Ok(result) => Some(result),
                Err(TryRecvError::Empty) => None,
                Err(TryRecvError::Disconnected) => {
                    Some(Err("Test notification failed.".to_string()))
                }
            };
            if let Some(result) = result {
                self.test_notification_rx = None;
                match result {
                    Ok(msg) => self.set_banner(msg, false),
                    Err(err) => self.set_banner(err, true),
                }
            }
        }

        // Poll native folder picker result
        if let Some(ref rx) = self.folder_picker_rx {
            if let Ok(picked) = rx.try_recv() {
                self.folder_picker_rx = None;
                if let Some(path) = picked {
                    let game_id = if self.selected_game_for_folder.trim().is_empty() {
                        None
                    } else {
                        Some(self.selected_game_for_folder.trim().to_string())
                    };
                    if let Some(ref backend) = self.backend {
                        match backend.add_game_folder(game_id, &path) {
                            Ok(()) => {
                                self.set_banner(
                                    format!("Added game folder {}", path.display()),
                                    false,
                                );
                                self.refresh_snapshot();
                            }
                            Err(err) => self.set_banner(err, true),
                        }
                    }
                }
            }
        }

        // Poll browser OAuth loopback result
        if let Some(ref auth) = self.pending_auth {
            if let Ok(result) = auth.rx.try_recv() {
                self.pending_auth = None;
                match result {
                    Ok(creds) => {
                        let res = self
                            .backend
                            .as_ref()
                            .map(|b| b.save_account(creds.api_key, creds.username.clone()));
                        match res {
                            Some(Ok(())) => {
                                let label = creds
                                    .username
                                    .map(|u| format!("Signed in as @{}", u))
                                    .unwrap_or_else(|| "Signed in to OneHundo.org".to_string());
                                self.set_banner(label, false);
                                self.refresh_snapshot();
                            }
                            Some(Err(err)) => self.set_banner(err, true),
                            None => {}
                        }
                    }
                    Err(err) => self.set_banner(err, true),
                }
            }
        }

        if let Some((_, ts)) = &self.banner {
            if ts.elapsed() > Duration::from_secs(7) {
                self.banner = None;
            }
        }
    }

    fn logic(&mut self, ctx: &egui::Context) {
        while let Ok(cmd) = self.tray_rx.try_recv() {
            match self.handle_tray_command(cmd) {
                Some(TrayOutcome::OpenWindow) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
                    ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                }
                Some(TrayOutcome::Quit) => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
                None => {}
            }
        }
        self.poll_async();

        if self.last_refresh.elapsed() >= Duration::from_secs(2) {
            self.refresh_snapshot();
        }
        ctx.request_repaint_after(Duration::from_secs(2));
    }

    fn ui(&mut self, ui: &mut egui::Ui) {
        egui::Panel::top("onehundo_top_bar")
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                self.render_header(ui);
            });

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(PAPER)
                    .inner_margin(Margin::same(24)),
            )
            .show(ui, |ui| {
                ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    self.render_banner(ui);
                    self.render_mode_notice(ui);
                    self.render_update_notice(ui);
                    if let Some(ref err) = self.snapshot_error {
                        egui::Frame::new()
                            .fill(SURFACE_2)
                            .stroke(Stroke::new(1.0, ERROR))
                            .inner_margin(Margin::same(12))
                            .show(ui, |ui| {
                                ui.label(RichText::new(err).size(13.0).color(INK));
                            });
                        ui.add_space(12.0);
                    }

                    match self.tab {
                        Tab::Profile => self.render_profile_tab(ui),
                        Tab::Library => self.render_library_tab(ui),
                        Tab::Account => self.render_account_tab(ui),
                    }
                });
            });
    }

    fn render_header(&mut self, ui: &mut egui::Ui) {
        // Register the whole title-bar surface first. Child controls below keep their own
        // hit targets, while empty header space remains a reliable window drag handle.
        let drag_rect = egui::Rect::from_min_size(
            ui.cursor().min,
            Vec2::new(ui.available_width(), 52.0),
        );
        let drag = ui.interact(
            drag_rect,
            ui.scope_id().with("titlebar_drag"),
            egui::Sense::click_and_drag(),
        );
        if drag.drag_started() {
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::StartDrag);
        }
        egui::Frame::new()
            .fill(SURFACE)
            .stroke(Stroke::new(1.0, LINE))
            .inner_margin(Margin::symmetric(18, 8))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    wordmark_square(ui);
                    ui.add_space(18.0);

                    for (tab, label) in [
                        (Tab::Profile, "Profile"),
                        (Tab::Library, "Library"),
                    ] {
                        let active = self.tab == tab;
                        let resp = header_menu_button(ui, label, active, 66.0, 32.0);
                        if active {
                            ui.painter().line_segment(
                                [resp.rect.left_bottom(), resp.rect.right_bottom()],
                                Stroke::new(2.0, INK),
                            );
                        }
                        if resp.clicked() {
                            self.tab = tab;
                        }
                    }

                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        // The window buttons live in the custom title bar. Account stays the
                        // right-most navigation item, matching the platform header.
                        let close = header_window_button(ui, "×", 19.0);
                        if close.clicked() {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                        }
                        let maximize = header_window_button(ui, "□", 14.0);
                        if maximize.clicked() {
                            let maximized = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Maximized(!maximized));
                        }
                        let minimize = header_window_button(ui, "−", 17.0);
                        if minimize.clicked() {
                            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Minimized(true));
                        }

                        let username = self.snapshot.as_ref()
                            .and_then(|s| s.account_username.as_deref());
                        let account_label = username.map(|name| truncate_chars(name, 10)).unwrap_or_else(|| "Account".to_string());
                        let account = header_menu_button(ui, &account_label, self.tab == Tab::Account, 92.0, 32.0);
                        if account.clicked() {
                            self.tab = Tab::Account;
                        }

                    });
                });
            });
    }

    fn render_banner(&mut self, ui: &mut egui::Ui) {
        let Some((banner, _)) = self.banner.clone() else {
            return;
        };
        let accent = if banner.is_error { ERROR } else { INK };
        egui::Frame::new()
            .fill(SURFACE_2)
            .stroke(Stroke::new(1.0, accent))
            .corner_radius(CornerRadius::ZERO)
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&banner.message).size(13.0).color(INK));
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        if subtle_button(ui, "Dismiss").clicked() {
                            self.banner = None;
                        }
                    });
                });
            });
        ui.add_space(12.0);
    }

    /// One line above the tabs while an update waits for the player. The Account tab has the same
    /// actions in its Updates card, so it shows no line.
    fn render_update_notice(&mut self, ui: &mut egui::Ui) {
        let status = self.updater.status();
        let (text, version, restart) = match (&status.available, &status.installed) {
            (Some(r), _) if status.activity != Activity::Installing => (
                format!("OneHundo {} is available.", r.version),
                r.version.clone(),
                false,
            ),
            (None, Some(v)) => (
                format!("OneHundo {} is installed and starts with the next launch.", v),
                v.clone(),
                true,
            ),
            _ => return,
        };
        let key = format!("{}:{}", version, restart);
        if self.tab == Tab::Account || self.dismissed_update.as_ref() == Some(&key) {
            return;
        }
        egui::Frame::new()
            .fill(SURFACE_2)
            .stroke(Stroke::new(1.0, LINE_STRONG))
            .corner_radius(CornerRadius::ZERO)
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(text).size(13.0).color(INK));
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        if subtle_button(ui, "Later").clicked() {
                            self.dismissed_update = Some(key);
                        }
                        if restart {
                            if secondary_button(ui, "Restart now").clicked() {
                                self.restart_to_update(ui.ctx());
                            }
                        } else if self.updater.can_install() {
                            if secondary_button(ui, "Install update").clicked() {
                                self.start_install(ui.ctx());
                            }
                        } else if secondary_button(ui, "Open Downloads").clicked() {
                            let _ = open_in_browser(DOWNLOADS_URL);
                        }
                    });
                });
            });
        ui.add_space(12.0);
    }

    fn render_updates_card(&mut self, ui: &mut egui::Ui) {
        let status = self.updater.status();
        grid_card(ui, None, |ui| {
            ui.set_width(ui.available_width());
            section_heading(ui, "Updates");
            ui.add_space(12.0);

            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new(format!("OneHundo {}", self.updater.current_version()))
                            .font(semibold_font(14.0))
                            .color(INK),
                    );
                    muted_label(ui, &update_line(&status));
                });
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    let can_install = self.updater.can_install();
                    if status.activity != Activity::Idle {
                        // The line beside it says what is running.
                    } else if status.available.is_some() && can_install {
                        if primary_button(ui, "Install update").clicked() {
                            self.start_install(ui.ctx());
                        }
                    } else if status.available.is_some() {
                        if secondary_button(ui, "Open Downloads").clicked() {
                            let _ = open_in_browser(DOWNLOADS_URL);
                        }
                    } else {
                        if status.installed.is_some() && primary_button(ui, "Restart now").clicked() {
                            self.restart_to_update(ui.ctx());
                        }
                        if secondary_button(ui, "Check for updates").clicked() {
                            let ctx = ui.ctx().clone();
                            self.updater.check_in_background(move || ctx.request_repaint());
                        }
                    }
                });
            });
            if let Some(ref err) = status.error {
                ui.add_space(6.0);
                ui.label(RichText::new(err).size(12.5).color(ERROR));
            }
            // A newer onehundod, or one that could not be replaced at start (`core::takeover`).
            let daemon = self
                .snapshot
                .as_ref()
                .map(|s| s.client_version.clone().unwrap_or_default());
            let separate = self.backend.as_ref().is_some_and(|b| !b.is_embedded());
            if let Some(daemon) = daemon.filter(|d| separate && d != self.updater.current_version()) {
                ui.add_space(6.0);
                muted_label(
                    ui,
                    &if daemon.is_empty() {
                        "An older onehundod runs separately and is not updated here.".to_string()
                    } else {
                        format!("onehundod {} runs separately and is not updated here.", daemon)
                    },
                );
            }

            ui.add_space(12.0);
            ui.separator();
            ui.add_space(12.0);
            let mut settings = status.settings;
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("Check for updates automatically")
                            .font(semibold_font(14.0))
                            .color(INK),
                    );
                    muted_label(ui, "Looks on onehundo.org at start and every six hours.");
                });
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if toggle_switch(ui, &mut settings.auto_check).changed() {
                        self.save_update_settings(settings);
                    }
                });
            });
            if !self.updater.can_install() {
                return;
            }
            ui.add_space(12.0);
            ui.separator();
            ui.add_space(12.0);
            ui.add_enabled_ui(settings.auto_check, |ui| {
                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.label(
                            RichText::new("Install updates automatically")
                                .font(semibold_font(14.0))
                                .color(INK),
                        );
                        muted_label(
                            ui,
                            if settings.auto_check {
                                "Installs in the background. Never restarts OneHundo by itself."
                            } else {
                                "Needs automatic checks."
                            },
                        );
                    });
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        if toggle_switch(ui, &mut settings.auto_install).changed() {
                            self.save_update_settings(settings);
                            if settings.auto_install && status.available.is_some() {
                                self.start_install(ui.ctx());
                            }
                        }
                    });
                });
            });
        });
    }

    fn render_profile_tab(&mut self, ui: &mut egui::Ui) {
        let snap = self.snapshot.clone();
        let paused = snap.as_ref().map(|s| s.tracking_paused).unwrap_or(false);
        let active_game = snap.as_ref().and_then(Self::active_game_from_snapshot);
        let is_actively_tracking = !paused && active_game.is_some();

        // Hero status card
        let hero_accent = if paused {
            Some(WARNING)
        } else if is_actively_tracking {
            // Status marks are ink; the tape (teal) is decoration only (DESIGN.md §2).
            Some(INK)
        } else {
            Some(LINE_STRONG)
        };

        grid_card(ui, hero_accent, |ui| {
            ui.set_width(ui.available_width());
            if paused {
                ui.label(
                    RichText::new("Tracking paused")
                        .font(display_font(24.0))
                        .color(INK),
                );
                ui.add_space(4.0);
                muted_label(ui, "Resume tracking to detect games and saves.");
            } else if let Some(ref game) = active_game {
                ui.horizontal(|ui| {
                    let (dot, _) =
                        ui.allocate_exact_size(Vec2::splat(7.0), egui::Sense::hover());
                    ui.painter().rect_filled(dot, CornerRadius::ZERO, INK);
                    ui.label(
                        RichText::new("Tracking")
                            .font(semibold_font(13.0))
                            .color(INK),
                    );
                });
                ui.add_space(6.0);
                ui.label(RichText::new(&game.title).font(display_font(24.0)).color(INK));
                ui.add_space(12.0);

                if let Some(ref s) = snap {
                    trust_lines(ui, &UnlockTrust::for_game(s, &game.canonical_game_id));
                }
                ui.add_space(14.0);

                ui.horizontal(|ui| {
                    let count_text = if game.total_achievements > 0 {
                        format!(
                            "{} / {} achievements · {}%",
                            game.unlocked_count, game.total_achievements, game.completion_percent
                        )
                    } else {
                        format!("{} unlocked", game.unlocked_count)
                    };
                    ui.label(
                        RichText::new(count_text)
                            .font(semibold_font(14.0))
                            .color(INK),
                    );
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        let sync_note = match snap.as_ref() {
                            Some(s) if s.account_signed_in && s.sync_queue_depth > 0 => {
                                format!("{} queued to sync", s.sync_queue_depth)
                            }
                            Some(s) if s.account_signed_in => "Auto-sync active".to_string(),
                            _ => "Saved locally · Sign in to sync".to_string(),
                        };
                        ui.label(RichText::new(sync_note).size(12.0).color(INK_2));
                    });
                });
                ui.add_space(8.0);
                progress_bar(ui, game.unlocked_count, game.total_achievements.max(1), 8.0);
                if let Some(base) = snap
                    .as_ref()
                    .and_then(|s| s.platform_url.as_deref())
                    .map(str::trim)
                    .filter(|u| u.starts_with("https://") || u.starts_with("http://127.0.0.1"))
                {
                    ui.add_space(10.0);
                    if subtle_button(ui, "Events & packs on OneHundo").clicked() {
                        let target = format!("{}/community#events", base.trim_end_matches('/'));
                        let _ = open_in_browser(&target);
                    }
                }
            } else {
                ui.label(
                    RichText::new("No game detected")
                        .font(display_font(24.0))
                        .color(INK),
                );
                ui.add_space(4.0);
                muted_label(ui, "Waiting for a supported game.");
            }
        });

        ui.add_space(14.0);

        // Quick controls bar
        grid_card(ui, None, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.add_enabled_ui(self.test_notification_rx.is_none(), |ui| {
                    if secondary_button(ui, "Send test notification").clicked() {
                        self.start_test_notification();
                    }
                });
                let pause_label = if paused {
                    "Resume tracking"
                } else {
                    "Pause tracking"
                };
                if secondary_button(ui, pause_label).clicked() {
                    self.toggle_pause();
                }

                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    if let Some(ref s) = snap {
                        if s.account_signed_in {
                            let sync_label = if s.sync_queue_depth > 0 {
                                format!("Sync now ({})", s.sync_queue_depth)
                            } else {
                                "Sync now".to_string()
                            };
                            if subtle_button(ui, &sync_label).clicked() {
                                if let Some(ref backend) = self.backend {
                                    match backend.sync_now() {
                                        Ok(msg) => {
                                            self.set_banner(msg, false);
                                            self.refresh_snapshot();
                                        }
                                        Err(err) => self.set_banner(err, true),
                                    }
                                }
                            }
                        } else if subtle_button(ui, "Sign in to sync").clicked() {
                            self.tab = Tab::Account;
                        }
                    }
                });
            });
        });

        ui.add_space(14.0);

        // Recent Unlocks (compact: latest 10; live/cached GET /v1/profile with local fallback)
        if let Some(ref rx) = self.profile_rx {
            match rx.try_recv() {
                Ok(Ok(summary)) => {
                    self.profile_summary = Some(summary);
                    self.profile_rx = None;
                }
                Ok(Err(_)) | Err(TryRecvError::Disconnected) => {
                    self.profile_rx = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        let signed_in = snap.as_ref().map(|s| s.account_signed_in).unwrap_or(false);
        if signed_in
            && self.profile_rx.is_none()
            && self.last_profile_fetch.elapsed() >= Duration::from_secs(120)
        {
            if let Some(ref backend) = self.backend {
                self.last_profile_fetch = Instant::now();
                let backend = Arc::clone(backend);
                let snap_clone = snap.clone();
                let (tx, rx) = mpsc::channel();
                self.profile_rx = Some(rx);
                let ctx = ui.ctx().clone();
                std::thread::spawn(move || {
                    let _ = tx.send(backend.fetch_and_cache_profile(snap_clone.as_ref()));
                    ctx.request_repaint();
                });
            }
        }

        grid_card(ui, None, |ui| {
            ui.set_width(ui.available_width());
            section_heading(ui, "Recent unlocks");
            ui.add_space(10.0);

            let remote_rows = self
                .profile_summary
                .as_ref()
                .filter(|p| !p.recent_unlocks.is_empty())
                .map(|p| p.recent_unlocks.as_slice());

            if let Some(items) = remote_rows {
                for (idx, item) in items.iter().take(10).enumerate() {
                    if idx > 0 {
                        ui.separator();
                    }
                    let row_width = ui.available_width();
                    ui.allocate_ui_with_layout(
                        Vec2::new(row_width, 44.0),
                        egui::Layout::left_to_right(Align::Center),
                        |row| {
                            let right_width = 128.0;
                            let text_width = (row_width - right_width - 12.0).max(80.0);
                            row.allocate_ui_with_layout(
                                Vec2::new(text_width, 42.0),
                                egui::Layout::top_down(Align::Min),
                                |text| {
                                    text.add_sized(
                                        Vec2::new(text_width, 21.0),
                                        egui::Label::new(
                                            RichText::new(&item.achievement_title)
                                                .font(semibold_font(13.0))
                                                .color(INK),
                                        )
                                        .truncate(),
                                    );
                                    text.add_sized(
                                        Vec2::new(text_width, 18.0),
                                        egui::Label::new(
                                            RichText::new(&item.game_title).size(12.0).color(INK_2),
                                        )
                                        .truncate(),
                                    );
                                },
                            );
                            row.with_layout(egui::Layout::right_to_left(Align::Center), |meta| {
                                meta.allocate_ui_with_layout(
                                    Vec2::new(right_width, 40.0),
                                    egui::Layout::top_down(Align::Max),
                                    |col| {
                                        let when = format_unlock_date(item.unlocked_at.as_deref());
                                        col.add_sized(
                                            Vec2::new(right_width, 18.0),
                                            egui::Label::new(
                                                RichText::new(when).size(11.5).color(INK_3),
                                            )
                                            .truncate(),
                                        );
                                        col.add_sized(
                                            Vec2::new(right_width, 18.0),
                                            egui::Label::new(
                                                RichText::new(&item.provenance_label)
                                                    .size(11.5)
                                                    .color(INK_2),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                            });
                        },
                    );
                }
            } else {
                let recent = snap
                    .as_ref()
                    .map(|s| s.recent_trophies.as_slice())
                    .unwrap_or(&[]);
                if recent.is_empty() {
                    empty_state(ui, "No recent unlocks yet", "Unlocks will appear here.");
                } else {
                    for (idx, item) in recent.iter().take(10).enumerate() {
                        if idx > 0 {
                            ui.separator();
                        }
                        let row_width = ui.available_width();
                        ui.allocate_ui_with_layout(
                            Vec2::new(row_width, 44.0),
                            egui::Layout::left_to_right(Align::Center),
                            |row| {
                                let right_width = 112.0;
                                let text_width = (row_width - right_width - 12.0).max(80.0);
                                row.allocate_ui_with_layout(
                                    Vec2::new(text_width, 42.0),
                                    egui::Layout::top_down(Align::Min),
                                    |text| {
                                        text.add_sized(
                                            Vec2::new(text_width, 21.0),
                                            egui::Label::new(
                                                RichText::new(&item.achievement_title)
                                                    .font(semibold_font(13.0))
                                                    .color(INK),
                                            )
                                            .truncate(),
                                        );
                                        text.add_sized(
                                            Vec2::new(text_width, 18.0),
                                            egui::Label::new(
                                                RichText::new(&item.game_title)
                                                    .size(12.0)
                                                    .color(INK_2),
                                            )
                                            .truncate(),
                                        );
                                    },
                                );
                                row.with_layout(egui::Layout::right_to_left(Align::Center), |date| {
                                    let when = format_unlock_date(item.unlocked_at.as_deref());
                                    date.add_sized(
                                        Vec2::new(right_width, 18.0),
                                        egui::Label::new(
                                            RichText::new(when).size(11.5).color(INK_3),
                                        )
                                        .truncate(),
                                    );
                                });
                            },
                        );
                    }
                }
            }
        });
    }

    fn render_library_tab(&mut self, ui: &mut egui::Ui) {
        let snap = self.snapshot.clone();

        // Custom folders card
        grid_card(ui, None, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                section_heading(ui, "Game folders");
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    let picking = self.folder_picker_rx.is_some();
                    ui.add_enabled_ui(!picking, |ui| {
                        if primary_button(ui, "Add game folder").clicked() {
                            let (tx, rx) = mpsc::channel();
                            self.folder_picker_rx = Some(rx);
                            let ctx = ui.ctx().clone();
                            std::thread::spawn(move || {
                                let picked = rfd::FileDialog::new()
                                    .set_title("Select game or save folder")
                                    .pick_folder();
                                let _ = tx.send(picked);
                                ctx.request_repaint();
                            });
                        }
                    });
                });
            });
            ui.add_space(6.0);
            muted_label(
                ui,
                "Running games are detected automatically. Add custom install or save folders below for non-standard locations.",
            );
            ui.add_space(10.0);

            if let Some(ref s) = snap {
                let selected_label = if self.selected_game_for_folder.is_empty() {
                    "Auto-detect game".to_string()
                } else {
                    s.library_games
                        .iter()
                        .find(|g| g.canonical_game_id == self.selected_game_for_folder)
                        .map(|g| g.title.clone())
                        .unwrap_or_else(|| self.selected_game_for_folder.clone())
                };
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Bind new folder to:").size(12.5).color(INK_2));
                    egui::ComboBox::from_id_salt("folder_game_bind")
                        .selected_text(selected_label)
                        .width(280.0)
                        .show_ui(ui, |ui| {
                            ui.selectable_value(
                                &mut self.selected_game_for_folder,
                                String::new(),
                                "Auto-detect game",
                            );
                            for g in &s.library_games {
                                ui.selectable_value(
                                    &mut self.selected_game_for_folder,
                                    g.canonical_game_id.clone(),
                                    &g.title,
                                );
                            }
                        });
                });
                ui.add_space(10.0);

                if s.watched_dirs.is_empty() {
                    muted_label(ui, "No custom folders configured yet.");
                } else {
                    let mut remove_target: Option<PathBuf> = None;
                    for (idx, w) in s.watched_dirs.iter().enumerate() {
                        if idx > 0 {
                            ui.separator();
                        }
                        let game_name = w
                            .canonical_game_id
                            .as_deref()
                            .and_then(|gid| {
                                s.library_games
                                    .iter()
                                    .find(|g| g.canonical_game_id == gid)
                                    .map(|g| g.title.as_str())
                            })
                            .or(w.canonical_game_id.as_deref())
                            .unwrap_or("Auto-detect");
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.label(
                                    RichText::new(w.path.display().to_string())
                                        .font(semibold_font(13.0))
                                        .color(INK),
                                );
                                ui.label(RichText::new(game_name).size(12.0).color(INK_2));
                            });
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                if subtle_button(ui, "Remove").clicked() {
                                    remove_target = Some(w.path.clone());
                                }
                            });
                        });
                    }
                    if let Some(target) = remove_target {
                        if let Some(ref backend) = self.backend {
                            match backend.remove_game_folder(&target) {
                                Ok(_) => {
                                    self.set_banner(
                                        format!("Removed folder {}", target.display()),
                                        false,
                                    );
                                    self.refresh_snapshot();
                                }
                                Err(err) => self.set_banner(err, true),
                            }
                        }
                    }
                }
            }
        });

        ui.add_space(14.0);

        // Supported games & library list
        grid_card(ui, None, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                section_heading(ui, "Supported games");
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.library_filter)
                            .hint_text("Filter games…")
                            .desired_width(210.0),
                    );
                });
            });
            ui.add_space(12.0);

            if let Some(ref s) = snap {
                let needle = self.library_filter.trim().to_ascii_lowercase();
                let games: Vec<&LibraryGameProgress> = s
                    .library_games
                    .iter()
                    .filter(|g| {
                        needle.is_empty()
                            || g.title.to_ascii_lowercase().contains(&needle)
                            || g.canonical_game_id.to_ascii_lowercase().contains(&needle)
                    })
                    .collect();

                if games.is_empty() {
                    empty_state(
                        ui,
                        "No matching games",
                        "Try clearing the filter or placing a .onehundo pack in your packs folder.",
                    );
                } else {
                    for (idx, g) in games.iter().enumerate() {
                        if idx > 0 {
                            ui.add_space(6.0);
                            ui.separator();
                            ui.add_space(6.0);
                        }
                        ui.horizontal(|ui| {
                            ui.vertical(|ui| {
                                ui.horizontal(|ui| {
                                    if g.active {
                                        let (dot, _) = ui.allocate_exact_size(
                                            Vec2::splat(7.0),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().rect_filled(dot, CornerRadius::ZERO, INK);
                                    }
                                    ui.label(
                                        RichText::new(&g.title)
                                            .font(semibold_font(14.0))
                                            .color(INK),
                                    );
                                    if g.active {
                                        ui.label(
                                            RichText::new("Tracking")
                                                .font(semibold_font(12.0))
                                                .color(INK_2),
                                        );
                                    }
                                });
                                ui.label(
                                    RichText::new(&g.edition_or_pack)
                                        .size(12.0)
                                        .color(INK_2),
                                );
                                if g.active {
                                    let trust = UnlockTrust::for_game(s, &g.canonical_game_id);
                                    ui.label(
                                        RichText::new(trust.label())
                                            .size(12.0)
                                            .color(trust_color(&trust)),
                                    );
                                }
                            });
                            ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                                ui.label(
                                    RichText::new(format!(
                                        "{} / {} · {}%",
                                        g.unlocked_count, g.total_achievements, g.completion_percent
                                    ))
                                    .font(semibold_font(12.5))
                                    .color(if g.unlocked_count > 0 { INK } else { INK_2 }),
                                );
                            });
                        });
                        ui.add_space(4.0);
                        progress_bar(ui, g.unlocked_count, g.total_achievements.max(1), 4.0);
                    }
                }
            }
        });
    }

    fn render_account_tab(&mut self, ui: &mut egui::Ui) {
        let snap = self.snapshot.clone();
        let signed_in = snap.as_ref().map(|s| s.account_signed_in).unwrap_or(false);
        let username = snap
            .as_ref()
            .and_then(|s| s.account_username.clone());
        let device_registered = snap
            .as_ref()
            .map(|s| s.sync.device_registered)
            .unwrap_or(false);
        let last_sync_err = snap
            .as_ref()
            .and_then(|s| s.sync.last_sync_error.clone());
        let active_mode = snap
            .as_ref()
            .map(|s| s.active_progression_mode)
            .unwrap_or(ProgressionMode::Standard);

        grid_card(ui, if signed_in { Some(INK) } else { None }, |ui| {
            ui.set_width(ui.available_width());
            section_heading(ui, "OneHundo account");
            ui.add_space(8.0);

            if let Some(ref auth) = self.pending_auth {
                let auth_url = auth.auth_url.clone();
                let fallback_url = auth.fallback_url.clone();
                let cancel_flag = std::sync::Arc::clone(&auth.cancel_flag);
                let mut cancel_requested = false;
                muted_label(
                    ui,
                    "Complete sign-in in your browser tab to link this computer to OneHundo.org.",
                );
                ui.add_space(12.0);
                ui.horizontal(|ui| {
                    if secondary_button(ui, "Reopen browser").clicked() {
                        let _ = open_in_browser(&auth_url);
                    }
                    if subtle_button(ui, "Open account keys").clicked() {
                        let _ = open_in_browser(&fallback_url);
                    }
                    if subtle_button(ui, "Cancel").clicked() {
                        cancel_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                        cancel_requested = true;
                    }
                });
                if cancel_requested {
                    self.pending_auth = None;
                }
            } else if signed_in {
                let handle = username.as_deref().and_then(account_handle);
                if handle.is_some() {
                    muted_label(ui, "Signed in as");
                }
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(handle.as_deref().unwrap_or("Account name unknown"))
                            .font(display_font(20.0))
                            .color(INK),
                    );
                    ui.add_space(10.0);
                    status_badge(
                        ui,
                        if device_registered {
                            "Synced"
                        } else {
                            "Connected"
                        },
                        // No success color: "Synced" is plain ink (DESIGN.md §2).
                        INK,
                    );
                });
                ui.add_space(6.0);
                if handle.is_none() {
                    // An API key added by hand, or a sign-in from before names were stored.
                    muted_label(
                        ui,
                        "This sign-in has no account name with it. Sign in again to show it.",
                    );
                }
                if let Some(err) = last_sync_err {
                    ui.label(RichText::new(err).size(12.5).color(WARNING));
                    ui.add_space(6.0);
                } else {
                    muted_label(
                        ui,
                        "Achievements and completions sync automatically to OneHundo.org.",
                    );
                }
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if handle.is_none() && secondary_button(ui, "Sign in again").clicked() {
                        self.begin_sign_in();
                    }
                    if secondary_button(ui, "Sync now").clicked() {
                        if let Some(ref backend) = self.backend {
                            match backend.sync_now() {
                                Ok(msg) => {
                                    self.set_banner(msg, false);
                                    self.refresh_snapshot();
                                }
                                Err(err) => self.set_banner(err, true),
                            }
                        }
                    }
                    if subtle_button(ui, "Sign out").clicked() {
                        if let Some(ref backend) = self.backend {
                            match backend.sign_out() {
                                Ok(()) => {
                                    self.set_banner("Signed out of OneHundo.org", false);
                                    self.refresh_snapshot();
                                }
                                Err(err) => self.set_banner(err, true),
                            }
                        }
                    }
                });
            } else {
                muted_label(
                    ui,
                    "Sign in once to sync your achievements across devices and your public profile.",
                );
                ui.add_space(14.0);
                ui.horizontal(|ui| {
                    if primary_button(ui, "Sign in with OneHundo.org").clicked() {
                        self.begin_sign_in();
                    }
                    let toggle_lbl = if self.show_manual_key {
                        "Hide API key"
                    } else {
                        "Use API key instead"
                    };
                    if subtle_button(ui, toggle_lbl).clicked() {
                        self.show_manual_key = !self.show_manual_key;
                    }
                });

                if self.show_manual_key {
                    ui.add_space(12.0);
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.manual_api_key)
                                .password(true)
                                .hint_text("oh_live_...")
                                .desired_width(320.0),
                        );
                        if secondary_button(ui, "Save key").clicked() {
                            let key = self.manual_api_key.trim().to_string();
                            if let Some(ref backend) = self.backend {
                                match backend.save_account(key, None) {
                                    Ok(()) => {
                                        self.manual_api_key.clear();
                                        self.show_manual_key = false;
                                        self.set_banner("Account API key saved", false);
                                        self.refresh_snapshot();
                                    }
                                    Err(err) => self.set_banner(err, true),
                                }
                            }
                        }
                    });
                }
            }
        });

        ui.add_space(14.0);

        // Launch at login card
        grid_card(ui, None, |ui| {
            ui.set_width(ui.available_width());
            section_heading(ui, "Preferences");
            ui.add_space(12.0);

            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.label(
                        RichText::new("Launch at login")
                            .font(semibold_font(14.0))
                            .color(INK),
                    );
                    muted_label(
                        ui,
                        "Start OneHundo silently in the system tray when you log in.",
                    );
                });
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    let mut val = self.launch_at_login;
                    if toggle_switch(ui, &mut val).changed() {
                        self.toggle_launch_at_login(Some(val));
                    }
                });
            });
        });

        ui.add_space(14.0);
        self.render_notifications_card(ui);
        ui.add_space(14.0);
        self.render_updates_card(ui);
        ui.add_space(14.0);
        self.render_advanced_card(ui, active_mode);
    }

    /// Encore and Spectator sit here, out of the way: Standard is the default and needs no choice.
    fn render_advanced_card(&mut self, ui: &mut egui::Ui, active_mode: ProgressionMode) {
        let mut chosen = active_mode;
        grid_card(ui, None, |ui| {
            ui.set_width(ui.available_width());
            section_heading(ui, "Advanced");
            ui.add_space(12.0);
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Progression mode")
                        .font(semibold_font(14.0))
                        .color(INK),
                );
                ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                    egui::ComboBox::from_id_salt("progression_mode")
                        .selected_text(mode_label(active_mode))
                        .show_ui(ui, |ui| {
                            for mode in [
                                ProgressionMode::Standard,
                                ProgressionMode::Encore,
                                ProgressionMode::Spectator,
                            ] {
                                ui.selectable_value(&mut chosen, mode, mode_label(mode));
                            }
                        });
                });
            });
            muted_label(ui, mode_help(active_mode));
        });
        if chosen != active_mode {
            self.switch_mode(chosen);
        }
    }

    fn switch_mode(&mut self, mode: ProgressionMode) {
        let Some(ref backend) = self.backend else {
            return;
        };
        match backend.set_progression_mode(mode) {
            Ok(()) => {
                self.set_banner(format!("Switched to {} mode", mode_label(mode)), false);
                self.refresh_snapshot();
            }
            Err(err) => self.set_banner(err, true),
        }
    }

    /// Shown above every tab while the daemon is not in Standard mode, so the switch is not forgotten.
    fn render_mode_notice(&mut self, ui: &mut egui::Ui) {
        let Some(mode) = self.snapshot.as_ref().map(|s| s.active_progression_mode) else {
            return;
        };
        let Some(text) = mode_notice(mode) else {
            return;
        };
        let mut back = false;
        egui::Frame::new()
            .fill(SURFACE_2)
            .stroke(Stroke::new(1.0, WARNING))
            .corner_radius(CornerRadius::ZERO)
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(text).size(13.0).color(INK));
                    ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
                        back = secondary_button(ui, "Back to Standard").clicked();
                    });
                });
            });
        ui.add_space(12.0);
        if back {
            self.switch_mode(ProgressionMode::Standard);
        }
    }

    fn render_notifications_card(&mut self, ui: &mut egui::Ui) {
        // A separate, older daemon has no such settings.
        let Some(saved) = self.snapshot.as_ref().and_then(|s| s.notification_settings) else {
            return;
        };
        let mut settings = saved;
        grid_card(ui, None, |ui| {
            ui.set_width(ui.available_width());
            section_heading(ui, "Notifications");
            ui.add_space(12.0);
            setting_row(
                ui,
                "Show over fullscreen games",
                "SteamOS Gaming Mode may still hide banners in exclusive fullscreen. Use borderless windowed mode there, or rely on the unlock sound.",
                &mut settings.show_over_fullscreen,
            );
            ui.add_space(12.0);
            ui.separator();
            ui.add_space(12.0);
            setting_row(
                ui,
                "Play unlock sound",
                "A short chime with each unlock.",
                &mut settings.unlock_sound,
            );
        });
        if settings != saved {
            match self.backend.as_ref().map(|b| b.set_notification_settings(settings)) {
                Some(Ok(())) => self.refresh_snapshot(),
                Some(Err(e)) => self.set_banner(e, true),
                None => {}
            }
        }
    }
}

/// The one line under the version in the Updates card.
fn update_line(status: &UpdateStatus) -> String {
    match (status.activity, &status.available, &status.installed) {
        (Activity::Checking, _, _) => "Checking for updates…".to_string(),
        (Activity::Installing, _, _) => "Downloading and installing…".to_string(),
        (_, Some(r), _) => format!(
            "{} is available · {}.{} MB",
            r.version,
            // Rounded down to one decimal, as on the Downloads page.
            r.size_bytes / (1024 * 1024),
            r.size_bytes * 10 / (1024 * 1024) % 10
        ),
        (_, None, Some(v)) => format!("{} is installed and starts with the next launch.", v),
        (_, None, None) if status.checked => "Up to date.".to_string(),
        (_, None, None) => "Not checked yet.".to_string(),
    }
}

fn mode_label(mode: ProgressionMode) -> &'static str {
    match mode {
        ProgressionMode::Standard => "Standard",
        ProgressionMode::Encore => "Encore",
        ProgressionMode::Spectator => "Spectator",
    }
}

fn mode_help(mode: ProgressionMode) -> &'static str {
    match mode {
        ProgressionMode::Standard => "Standard: unlocks are saved to your progress.",
        ProgressionMode::Encore => {
            "Encore: replay runs are logged separately and first unlock times are kept."
        }
        ProgressionMode::Spectator => {
            "Spectator: shows unlocks for testing packs and never changes your progress."
        }
    }
}

/// The warning line for a mode other than Standard; Standard shows none.
fn mode_notice(mode: ProgressionMode) -> Option<&'static str> {
    match mode {
        ProgressionMode::Standard => None,
        ProgressionMode::Encore => Some(
            "Encore mode is on: unlocks are logged as replays and first unlock times stay as they are.",
        ),
        ProgressionMode::Spectator => {
            Some("Spectator mode is on: nothing you unlock is saved to your progress.")
        }
    }
}

/// A named toggle with its explanation under it, which wraps instead of pushing the toggle out.
fn setting_row(ui: &mut egui::Ui, label: &str, help: &str, value: &mut bool) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(label).font(semibold_font(14.0)).color(INK));
        ui.with_layout(egui::Layout::right_to_left(Align::Center), |ui| {
            toggle_switch(ui, value);
        });
    });
    muted_label(ui, help);
}

/// The account's handle as shown: "@name", or nothing when no name is known.
fn account_handle(username: &str) -> Option<String> {
    let name = username.trim().trim_start_matches('@');
    (!name.is_empty()).then(|| format!("@{}", name))
}

/// Repaints the window, if one is open.
fn wake_window(ctx_holder: &Mutex<Option<egui::Context>>) {
    if let Some(ctx) = ctx_holder.lock().unwrap().as_ref() {
        ctx.request_repaint();
    }
}

fn header_menu_button(
    ui: &mut egui::Ui,
    label: &str,
    selected: bool,
    width: f32,
    height: f32,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(width, height), egui::Sense::click());
    let fill = if selected || response.hovered() { SURFACE_2 } else { SURFACE };
    ui.painter().rect_filled(rect, CornerRadius::ZERO, fill);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        semibold_font(13.0),
        if selected { INK } else { INK_2 },
    );
    response
}

fn header_window_button(ui: &mut egui::Ui, label: &str, size: f32) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(Vec2::new(34.0, 32.0), egui::Sense::click());
    if response.hovered() {
        ui.painter().rect_filled(rect, CornerRadius::ZERO, SURFACE_2);
    }
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(size),
        if response.hovered() { INK } else { INK_2 },
    );
    response
}

/// Ink only: a trusted session is no "success" color, and tape colors are never text.
fn trust_color(trust: &UnlockTrust) -> egui::Color32 {
    if trust.is_trusted() {
        INK
    } else {
        INK_2
    }
}

fn trust_lines(ui: &mut egui::Ui, trust: &UnlockTrust) {
    ui.label(
        RichText::new(trust.label())
            .font(semibold_font(13.0))
            .color(trust_color(trust)),
    );
    if let UnlockTrust::Trusted { pack } = trust {
        muted_label(ui, pack);
    }
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{}…", collected.trim_end())
    } else {
        collected
    }
}

/// The window: a view of the app for as long as it is open.
pub struct OneHundoWindow<'a> {
    app: &'a mut OneHundoApp,
}

impl<'a> OneHundoWindow<'a> {
    pub fn open(app: &'a mut OneHundoApp, cc: &eframe::CreationContext<'_>) -> Self {
        apply_grid_theme(&cc.egui_ctx);
        *app.tray_ctx_holder.lock().unwrap() = Some(cc.egui_ctx.clone());
        app.tray_model.handle_open_requested();
        Self { app }
    }
}

impl eframe::App for OneHundoWindow<'_> {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.app.logic(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.app.ui(ui);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_handle_names_the_account_or_nothing() {
        assert_eq!(account_handle("playerone").as_deref(), Some("@playerone"));
        assert_eq!(account_handle(" @playerone ").as_deref(), Some("@playerone"));
        for unknown in ["", "  ", "@"] {
            assert_eq!(account_handle(unknown), None, "{unknown:?}");
        }
    }

    #[test]
    fn only_encore_and_spectator_show_a_mode_notice() {
        assert_eq!(mode_notice(ProgressionMode::Standard), None);
        let encore = mode_notice(ProgressionMode::Encore).unwrap();
        assert!(encore.starts_with("Encore mode is on"), "{encore}");
        let spectator = mode_notice(ProgressionMode::Spectator).unwrap();
        assert!(spectator.starts_with("Spectator mode is on"), "{spectator}");
    }
}
