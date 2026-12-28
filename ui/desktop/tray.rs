#[cfg(target_os = "linux")]
use crate::ui::desktop::theme::{
    TRAY_ICON_IDLE_PNG, TRAY_ICON_PAUSED_PNG, TRAY_ICON_SIGNIN_PNG, TRAY_ICON_TRACKING_PNG,
};
use crate::ui::desktop::trust_view::UnlockTrust;
use eframe::egui;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayStatus {
    TrackingActive,
    Paused,
    SignInNeeded,
}

impl TrayStatus {
    pub fn derive(paused: bool, signed_in: bool) -> Self {
        if paused {
            Self::Paused
        } else if !signed_in {
            Self::SignInNeeded
        } else {
            Self::TrackingActive
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::TrackingActive => "Tracking active",
            Self::Paused => "Paused",
            Self::SignInNeeded => "Sign in needed",
        }
    }
}

/// Visual icon state for the OS system tray stripe:
/// - `ActiveGame`: vivid Teal stripe when a supported game is detected and actively tracked
/// - `Paused`: Warning Orange stripe when tracking is paused
/// - `SignInNeeded`: Neutral slate stripe + Coral badge when standing by locally (not signed in)
/// - `Idle`: Neutral slate stripe when standing by waiting for a game
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayVisualState {
    Idle,
    ActiveGame,
    Paused,
    SignInNeeded,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayCommand {
    OpenWindow,
    OpenUpdates,
    TogglePause,
    ToggleLaunchAtLogin,
    Quit,
}

/// What closing the window does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseAction {
    /// The window goes, the app stays in the tray and keeps tracking.
    HideToTray,
    Exit,
}

/// Why the app stopped waiting in the tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayOutcome {
    OpenWindow,
    Quit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrayModel {
    pub status: TrayStatus,
    pub paused: bool,
    pub signed_in: bool,
    pub launch_at_login: bool,
    pub window_visible: bool,
    pub quit_requested: bool,
    pub active_game_label: Option<String>,
    pub active_tracking_detail: Option<String>,
    /// What the tracked game's unlocks count as.
    pub active_trust: Option<UnlockTrust>,
    /// Set only while an update needs the player: "Update to 0.1.4…" or "Restart to update…".
    pub update_label: Option<String>,
}

impl TrayModel {
    pub fn new(paused: bool, signed_in: bool, launch_at_login: bool, window_visible: bool) -> Self {
        Self {
            status: TrayStatus::derive(paused, signed_in),
            paused,
            signed_in,
            launch_at_login,
            window_visible,
            quit_requested: false,
            active_game_label: None,
            active_tracking_detail: None,
            active_trust: None,
            update_label: None,
        }
    }

    pub fn sync_flags(
        &mut self,
        paused: bool,
        signed_in: bool,
        launch_at_login: bool,
        active_game_label: Option<String>,
    ) {
        self.paused = paused;
        self.signed_in = signed_in;
        self.launch_at_login = launch_at_login;
        self.status = TrayStatus::derive(paused, signed_in);
        self.active_game_label = active_game_label;
    }

    pub fn sync_state(
        &mut self,
        paused: bool,
        signed_in: bool,
        launch_at_login: bool,
        active_game_label: Option<String>,
        active_tracking_detail: Option<String>,
        active_trust: Option<UnlockTrust>,
    ) {
        self.sync_flags(paused, signed_in, launch_at_login, active_game_label);
        self.active_tracking_detail = active_tracking_detail;
        self.active_trust = active_trust;
    }

    pub fn visual_state(&self) -> TrayVisualState {
        if self.paused {
            TrayVisualState::Paused
        } else if self.active_game_label.is_some() {
            TrayVisualState::ActiveGame
        } else if !self.signed_in {
            TrayVisualState::SignInNeeded
        } else {
            TrayVisualState::Idle
        }
    }

    /// The window is closing. It hides to the tray only while a tray icon is really there to bring
    /// it back; without one the app would keep running with no way to reach it.
    pub fn handle_window_close_requested(&mut self, tray_shown: bool) -> CloseAction {
        self.window_visible = false;
        if self.quit_requested || !tray_shown {
            self.quit_requested = true;
            CloseAction::Exit
        } else {
            CloseAction::HideToTray
        }
    }

    pub fn handle_open_requested(&mut self) {
        self.window_visible = true;
    }

    pub fn handle_quit_requested(&mut self) {
        self.quit_requested = true;
        self.window_visible = false;
    }

    pub fn tooltip_summary(&self) -> String {
        match (self.visual_state(), &self.active_game_label) {
            (TrayVisualState::ActiveGame, Some(game)) => {
                format!("OneHundo — Tracking {}", game)
            }
            (TrayVisualState::Paused, _) => "OneHundo — Paused".to_string(),
            (TrayVisualState::SignInNeeded, _) => {
                "OneHundo — Standing by (local mode)".to_string()
            }
            (TrayVisualState::Idle, _) => "OneHundo — Standing by for games".to_string(),
            (_, _) => format!("OneHundo — {}", self.status.label()),
        }
    }

    pub fn tooltip_detail(&self) -> String {
        match (self.visual_state(), &self.active_game_label, &self.active_tracking_detail) {
            (TrayVisualState::ActiveGame, Some(game), Some(detail)) => {
                format!("Actively tracking {} ({})", game, detail)
            }
            (TrayVisualState::ActiveGame, Some(game), None) => {
                format!("Actively tracking {}", game)
            }
            (TrayVisualState::Paused, _, _) => {
                "Achievement tracking is paused".to_string()
            }
            (TrayVisualState::SignInNeeded, _, _) => {
                "Watching running games & save folders • Sign in to sync".to_string()
            }
            (TrayVisualState::Idle, _, _) => {
                "Watching running games & save folders automatically".to_string()
            }
            _ => self.status.label().to_string(),
        }
    }

    pub fn menu_status_label(&self) -> String {
        match (self.visual_state(), &self.active_game_label) {
            (TrayVisualState::ActiveGame, Some(game)) => match &self.active_trust {
                Some(trust) => format!("● Tracking: {} ({})", game, trust.tray_label()),
                None => format!("● Tracking: {}", game),
            },
            (TrayVisualState::Paused, _) => "⏸ Tracking paused".to_string(),
            (TrayVisualState::SignInNeeded, _) => {
                "○ Standing by (local mode · sign in to sync)".to_string()
            }
            (TrayVisualState::Idle, _) => "○ Standing by — no game open".to_string(),
            _ => self.status.label().to_string(),
        }
    }
}

#[cfg(target_os = "linux")]
mod linux_tray {
    use super::*;
    use ksni::blocking::TrayMethods;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::LazyLock;

    fn decode_sni_icon(png_bytes: &[u8]) -> Option<ksni::Icon> {
        let icon = eframe::icon_data::from_png_bytes(png_bytes).ok()?;
        let mut data = icon.rgba;
        for px in data.as_chunks_mut::<4>().0 {
            px.rotate_right(1); // RGBA -> ARGB network order expected by StatusNotifierItem
        }
        Some(ksni::Icon {
            width: icon.width as i32,
            height: icon.height as i32,
            data,
        })
    }

    static LINUX_ICON_IDLE: LazyLock<Option<ksni::Icon>> =
        LazyLock::new(|| decode_sni_icon(TRAY_ICON_IDLE_PNG));
    static LINUX_ICON_TRACKING: LazyLock<Option<ksni::Icon>> =
        LazyLock::new(|| decode_sni_icon(TRAY_ICON_TRACKING_PNG));
    static LINUX_ICON_PAUSED: LazyLock<Option<ksni::Icon>> =
        LazyLock::new(|| decode_sni_icon(TRAY_ICON_PAUSED_PNG));
    static LINUX_ICON_SIGNIN: LazyLock<Option<ksni::Icon>> =
        LazyLock::new(|| decode_sni_icon(TRAY_ICON_SIGNIN_PNG));

    pub struct OneHundoLinuxTray {
        pub model: TrayModel,
        pub tx: Sender<TrayCommand>,
        pub ctx_holder: Arc<Mutex<Option<egui::Context>>>,
        /// Whether the desktop has a tray showing our icon.
        pub shown: Arc<AtomicBool>,
    }

    impl OneHundoLinuxTray {
        fn wake_ui(&self) {
            if let Some(ctx) = self.ctx_holder.lock().unwrap().as_ref() {
                ctx.request_repaint();
            }
        }

        fn send_and_wake(&self, cmd: TrayCommand) {
            let _ = self.tx.send(cmd);
            self.wake_ui();
        }
    }

    impl ksni::Tray for OneHundoLinuxTray {
        fn id(&self) -> String {
            "onehundo".to_string()
        }

        fn title(&self) -> String {
            self.model.tooltip_summary()
        }

        fn icon_pixmap(&self) -> Vec<ksni::Icon> {
            let icon = match self.model.visual_state() {
                TrayVisualState::ActiveGame => LINUX_ICON_TRACKING.as_ref(),
                TrayVisualState::Paused => LINUX_ICON_PAUSED.as_ref(),
                TrayVisualState::SignInNeeded => LINUX_ICON_SIGNIN.as_ref(),
                TrayVisualState::Idle => LINUX_ICON_IDLE.as_ref(),
            };
            icon.cloned().into_iter().collect()
        }

        fn tool_tip(&self) -> ksni::ToolTip {
            ksni::ToolTip {
                title: self.model.tooltip_summary(),
                description: self.model.tooltip_detail(),
                ..Default::default()
            }
        }

        fn watcher_online(&self) {
            self.shown.store(true, Ordering::SeqCst);
        }

        fn watcher_offline(&self, reason: ksni::OfflineReason) -> bool {
            self.shown.store(false, Ordering::SeqCst);
            crate::log_line!("[onehundo-tray] no system tray: {:?}", reason);
            // Stay registered: the tray may come (back), at login or when the panel restarts.
            true
        }

        fn activate(&mut self, _x: i32, _y: i32) {
            self.send_and_wake(TrayCommand::OpenWindow);
        }

        fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
            use ksni::menu::*;
            let pause_label = if self.model.paused {
                "Resume tracking"
            } else {
                "Pause tracking"
            };
            let mut items: Vec<ksni::MenuItem<Self>> = vec![StandardItem {
                label: self.model.menu_status_label(),
                enabled: false,
                ..Default::default()
            }
            .into()];
            if self.model.visual_state() == TrayVisualState::ActiveGame {
                if let Some(ref detail) = self.model.active_tracking_detail {
                    items.push(
                        StandardItem {
                            label: format!("  {}", detail),
                            enabled: false,
                            ..Default::default()
                        }
                        .into(),
                    );
                }
            }
            items.push(MenuItem::Separator);
            if let Some(ref label) = self.model.update_label {
                items.push(
                    StandardItem {
                        label: label.clone(),
                        activate: Box::new(|this: &mut Self| {
                            this.send_and_wake(TrayCommand::OpenUpdates);
                        }),
                        ..Default::default()
                    }
                    .into(),
                );
            }
            items.extend([
                StandardItem {
                    label: "Open OneHundo".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        this.send_and_wake(TrayCommand::OpenWindow);
                    }),
                    ..Default::default()
                }
                .into(),
                StandardItem {
                    label: pause_label.to_string(),
                    activate: Box::new(|this: &mut Self| {
                        this.send_and_wake(TrayCommand::TogglePause);
                    }),
                    ..Default::default()
                }
                .into(),
                CheckmarkItem {
                    label: "Launch at login".to_string(),
                    checked: self.model.launch_at_login,
                    activate: Box::new(|this: &mut Self| {
                        this.send_and_wake(TrayCommand::ToggleLaunchAtLogin);
                    }),
                    ..Default::default()
                }
                .into(),
                MenuItem::Separator,
                StandardItem {
                    label: "Quit".to_string(),
                    activate: Box::new(|this: &mut Self| {
                        this.send_and_wake(TrayCommand::Quit);
                    }),
                    ..Default::default()
                }
                .into(),
            ]);
            items
        }
    }

    pub struct TrayHandle {
        handle: ksni::blocking::Handle<OneHundoLinuxTray>,
        shown: Arc<AtomicBool>,
    }

    impl TrayHandle {
        pub fn update(&self, model: &TrayModel) {
            let next = model.clone();
            let _ = self.handle.update(move |tray| {
                tray.model = next;
            });
        }

        pub fn is_shown(&self) -> bool {
            self.shown.load(Ordering::SeqCst) && !self.handle.is_closed()
        }
    }

    pub fn spawn_platform_tray(
        model: TrayModel,
        tx: Sender<TrayCommand>,
        ctx_holder: Arc<Mutex<Option<egui::Context>>>,
    ) -> Option<TrayHandle> {
        let shown = Arc::new(AtomicBool::new(true));
        let tray = OneHundoLinuxTray {
            model,
            tx,
            ctx_holder,
            shown: Arc::clone(&shown),
        };
        // A missing tray is reported to `watcher_offline` instead of failing here: at login the
        // app may well start before the panel.
        match tray.assume_sni_available(true).spawn() {
            Ok(handle) => Some(TrayHandle { handle, shown }),
            Err(err) => {
                crate::log_line!("[onehundo-tray] StatusNotifierItem tray unavailable: {}", err);
                None
            }
        }
    }
}

#[cfg(target_os = "windows")]
mod windows_tray {
    use super::*;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NOTIFYICONDATAW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DestroyWindow,
        DispatchMessageW, GetCursorPos, GetMessageW, LoadIconW, PostMessageW, PostQuitMessage,
        RegisterClassW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, CW_USEDEFAULT,
        IDI_APPLICATION, MF_CHECKED, MF_SEPARATOR, MF_STRING, MF_UNCHECKED, MSG, TPM_BOTTOMALIGN,
        TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK,
        WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
    };

    const TRAY_UID: u32 = 1;
    const WM_TRAY_ICON: u32 = WM_APP + 42;
    const WM_TRAY_UPDATE: u32 = WM_APP + 43;

    const CMD_OPEN: usize = 1001;
    const CMD_UPDATES: usize = 1002;
    const CMD_TOGGLE_PAUSE: usize = 1003;
    const CMD_TOGGLE_AUTOSTART: usize = 1004;
    const CMD_QUIT: usize = 1005;

    struct TrayContext {
        model: Mutex<TrayModel>,
        tx: Sender<TrayCommand>,
        ctx_holder: Arc<Mutex<Option<egui::Context>>>,
    }

    static TRAY_CTX: AtomicUsize = AtomicUsize::new(0);

    fn wide_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn write_tip(dst: &mut [u16; 128], tip: &str) {
        dst.fill(0);
        let units: Vec<u16> = tip.encode_utf16().take(127).collect();
        dst[..units.len()].copy_from_slice(&units);
    }

    fn emit(cmd: TrayCommand, ctx: &TrayContext) {
        let _ = ctx.tx.send(cmd);
        if let Ok(guard) = ctx.ctx_holder.lock() {
            if let Some(egui_ctx) = guard.as_ref() {
                egui_ctx.request_repaint();
            }
        }
    }

    unsafe fn apply_nid(hwnd: HWND, msg: u32, model: &TrayModel) -> bool {
        let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
        nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = hwnd;
        nid.uID = TRAY_UID;
        nid.uFlags = NIF_MESSAGE | NIF_ICON | NIF_TIP;
        nid.uCallbackMessage = WM_TRAY_ICON;
        nid.hIcon = LoadIconW(ptr::null_mut(), IDI_APPLICATION);
        write_tip(&mut nid.szTip, &model.tooltip_summary());
        Shell_NotifyIconW(msg, &nid) != 0
    }

    unsafe fn show_menu(hwnd: HWND, ctx: &TrayContext) {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return;
        }
        let (paused, launch_at_login, update_label) = match ctx.model.lock() {
            Ok(m) => (m.paused, m.launch_at_login, m.update_label.clone()),
            Err(_) => (false, false, None),
        };
        let open_w = wide_null("Open OneHundo");
        AppendMenuW(menu, MF_STRING, CMD_OPEN, open_w.as_ptr());
        if let Some(lbl) = update_label {
            let up_w = wide_null(&lbl);
            AppendMenuW(menu, MF_STRING, CMD_UPDATES, up_w.as_ptr());
        }
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        let pause_w = wide_null(if paused {
            "Resume tracking"
        } else {
            "Pause tracking"
        });
        AppendMenuW(menu, MF_STRING, CMD_TOGGLE_PAUSE, pause_w.as_ptr());
        let auto_w = wide_null("Launch at login");
        let auto_flags = MF_STRING | if launch_at_login { MF_CHECKED } else { MF_UNCHECKED };
        AppendMenuW(menu, auto_flags, CMD_TOGGLE_AUTOSTART, auto_w.as_ptr());
        AppendMenuW(menu, MF_SEPARATOR, 0, ptr::null());
        let quit_w = wide_null("Quit OneHundo");
        AppendMenuW(menu, MF_STRING, CMD_QUIT, quit_w.as_ptr());

        let mut pt = POINT { x: 0, y: 0 };
        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd);
        TrackPopupMenu(
            menu,
            TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            0,
            hwnd,
            ptr::null(),
        );
        DestroyMenu(menu);
    }

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let ptr = TRAY_CTX.load(Ordering::Acquire) as *const TrayContext;
        if !ptr.is_null() {
            let ctx = &*ptr;
            match msg {
                WM_TRAY_ICON => {
                    let event = (lparam & 0xFFFF) as u32;
                    if event == WM_RBUTTONUP {
                        show_menu(hwnd, ctx);
                        return 0;
                    } else if event == WM_LBUTTONUP || event == WM_LBUTTONDBLCLK {
                        emit(TrayCommand::OpenWindow, ctx);
                        return 0;
                    }
                }
                WM_TRAY_UPDATE => {
                    if let Ok(m) = ctx.model.lock() {
                        apply_nid(hwnd, NIM_MODIFY, &m);
                    }
                    return 0;
                }
                WM_COMMAND => {
                    let id = wparam & 0xFFFF;
                    let cmd = match id {
                        CMD_OPEN => Some(TrayCommand::OpenWindow),
                        CMD_UPDATES => Some(TrayCommand::OpenUpdates),
                        CMD_TOGGLE_PAUSE => Some(TrayCommand::TogglePause),
                        CMD_TOGGLE_AUTOSTART => Some(TrayCommand::ToggleLaunchAtLogin),
                        CMD_QUIT => Some(TrayCommand::Quit),
                        _ => None,
                    };
                    if let Some(c) = cmd {
                        emit(c, ctx);
                    }
                    return 0;
                }
                WM_DESTROY => {
                    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
                    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
                    nid.hWnd = hwnd;
                    nid.uID = TRAY_UID;
                    Shell_NotifyIconW(NIM_DELETE, &nid);
                    PostQuitMessage(0);
                    return 0;
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }

    pub struct TrayHandle {
        hwnd: AtomicUsize,
        shown: Arc<AtomicBool>,
        ctx: Arc<TrayContext>,
    }

    impl TrayHandle {
        pub fn update(&self, model: &TrayModel) {
            if let Ok(mut guard) = self.ctx.model.lock() {
                *guard = model.clone();
            }
            let hwnd = self.hwnd.load(Ordering::Acquire) as HWND;
            if !hwnd.is_null() {
                unsafe {
                    PostMessageW(hwnd, WM_TRAY_UPDATE, 0, 0);
                }
            }
        }

        pub fn is_shown(&self) -> bool {
            self.shown.load(Ordering::Acquire)
        }
    }

    impl Drop for TrayHandle {
        fn drop(&mut self) {
            let hwnd = self.hwnd.swap(0, Ordering::AcqRel) as HWND;
            if !hwnd.is_null() {
                unsafe {
                    DestroyWindow(hwnd);
                }
            }
            TRAY_CTX.store(0, Ordering::Release);
        }
    }

    pub fn spawn_platform_tray(
        model: TrayModel,
        tx: Sender<TrayCommand>,
        ctx_holder: Arc<Mutex<Option<egui::Context>>>,
    ) -> Option<TrayHandle> {
        let shown = Arc::new(AtomicBool::new(false));
        let shown_bg = Arc::clone(&shown);
        let ctx = Arc::new(TrayContext {
            model: Mutex::new(model.clone()),
            tx,
            ctx_holder,
        });
        let raw_ctx = Arc::as_ptr(&ctx) as usize;
        TRAY_CTX.store(raw_ctx, Ordering::Release);

        let (ready_tx, ready_rx) = std::sync::mpsc::channel::<usize>();
        thread::spawn(move || unsafe {
            let hinst = GetModuleHandleW(ptr::null());
            let class_name = wide_null("OneHundoTrayWindow");
            let mut wc: WNDCLASSW = std::mem::zeroed();
            wc.lpfnWndProc = Some(wnd_proc);
            wc.hInstance = hinst;
            wc.lpszClassName = class_name.as_ptr();
            RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                0,
                class_name.as_ptr(),
                class_name.as_ptr(),
                0,
                CW_USEDEFAULT,
                CW_USEDEFAULT,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                hinst,
                ptr::null(),
            );
            if hwnd.is_null() {
                let _ = ready_tx.send(0);
                return;
            }
            if apply_nid(hwnd, NIM_ADD, &model) {
                shown_bg.store(true, Ordering::Release);
            }
            let _ = ready_tx.send(hwnd as usize);

            let mut msg: MSG = std::mem::zeroed();
            while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        });

        let hwnd = ready_rx.recv().ok()?;
        if hwnd == 0 {
            TRAY_CTX.store(0, Ordering::Release);
            return None;
        }
        Some(TrayHandle {
            hwnd: AtomicUsize::new(hwnd),
            shown,
            ctx,
        })
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
mod fallback_tray {
    use super::*;

    pub struct TrayHandle;

    impl TrayHandle {
        pub fn update(&self, _model: &TrayModel) {}

        pub fn is_shown(&self) -> bool {
            false
        }
    }

    pub fn spawn_platform_tray(
        _model: TrayModel,
        _tx: Sender<TrayCommand>,
        _ctx_holder: Arc<Mutex<Option<egui::Context>>>,
    ) -> Option<TrayHandle> {
        None
    }
}

#[cfg(target_os = "linux")]
pub use linux_tray::{spawn_platform_tray, TrayHandle};

#[cfg(target_os = "windows")]
pub use windows_tray::{spawn_platform_tray, TrayHandle};

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub use fallback_tray::{spawn_platform_tray, TrayHandle};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_status_derives_correctly_across_states() {
        assert_eq!(TrayStatus::derive(false, true), TrayStatus::TrackingActive);
        assert_eq!(TrayStatus::derive(false, false), TrayStatus::SignInNeeded);
        assert_eq!(TrayStatus::derive(true, true), TrayStatus::Paused);
        assert_eq!(TrayStatus::derive(true, false), TrayStatus::Paused);
        assert_eq!(TrayStatus::TrackingActive.label(), "Tracking active");
        assert_eq!(TrayStatus::Paused.label(), "Paused");
        assert_eq!(TrayStatus::SignInNeeded.label(), "Sign in needed");
    }

    #[test]
    fn tray_visual_state_and_tooltips_highlight_active_game() {
        let mut model = TrayModel::new(false, false, false, true);
        assert_eq!(model.visual_state(), TrayVisualState::SignInNeeded);
        assert_eq!(model.menu_status_label(), "○ Standing by (local mode · sign in to sync)");

        // Even in local mode, launching a supported game switches the tray icon stripe to Teal (ActiveGame)
        model.sync_state(
            false,
            false,
            false,
            Some("Ocarina of Time".to_string()),
            Some("Running process detected · longshot (PID 4242)".to_string()),
            Some(UnlockTrust::SelfReported { reason: "unsigned pack" }),
        );
        assert_eq!(model.visual_state(), TrayVisualState::ActiveGame);
        assert_eq!(model.tooltip_summary(), "OneHundo — Tracking Ocarina of Time");
        assert!(model.tooltip_detail().contains("longshot (PID 4242)"));
        assert_eq!(model.menu_status_label(), "● Tracking: Ocarina of Time (self-reported)");

        // Signed in and idle returns to Idle visual state
        model.sync_state(false, true, false, None, None, None);
        assert_eq!(model.visual_state(), TrayVisualState::Idle);
        assert_eq!(model.menu_status_label(), "○ Standing by — no game open");

        // Pausing overrides active game state
        model.sync_state(true, true, false, Some("Ocarina of Time".to_string()), None, None);
        assert_eq!(model.visual_state(), TrayVisualState::Paused);
        assert_eq!(model.tooltip_summary(), "OneHundo — Paused");
    }

    #[test]
    fn window_close_hides_to_tray_until_quit_is_requested() {
        let mut model = TrayModel::new(false, true, false, true);
        assert_eq!(model.handle_window_close_requested(true), CloseAction::HideToTray);
        assert!(!model.window_visible);
        assert!(!model.quit_requested);

        // "Open OneHundo" brings the window back, and it can be closed again.
        model.handle_open_requested();
        assert!(model.window_visible);
        assert_eq!(model.handle_window_close_requested(true), CloseAction::HideToTray);

        // Quit from the tray really exits.
        model.handle_open_requested();
        model.handle_quit_requested();
        assert_eq!(model.handle_window_close_requested(true), CloseAction::Exit);
    }

    #[test]
    fn window_close_exits_when_no_tray_could_bring_it_back() {
        let mut model = TrayModel::new(false, true, false, true);
        assert_eq!(model.handle_window_close_requested(false), CloseAction::Exit);
        assert!(model.quit_requested);
        assert!(!model.window_visible);
    }
}
