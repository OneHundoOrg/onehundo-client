mod chime;
mod outstanding;

use crate::core::config::NotificationSettings;
use crate::core::types::{now_rfc3339, ProgressionMode, TrustTier, VerificationState};
use crate::icons::{resolve_source_gated_icon, IconVariant};
use chime::Chime;
#[cfg(all(unix, not(target_os = "macos")))]
use notify_rust::Hint;
use notify_rust::{Notification, NotificationHandle, Timeout, Urgency};
use outstanding::Outstanding;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::process::Command;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

const TROPHY_UNLOCK_PNG: &[u8] = include_bytes!("../desktop/assets/trophy_unlock.png");
const TROPHY_ACTIVE_PNG: &[u8] = include_bytes!("../desktop/assets/trophy_active.png");
const TROPHY_WARNING_PNG: &[u8] = include_bytes!("../desktop/assets/trophy_warning.png");

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationEvent {
    pub timestamp: String,
    pub kind: String,
    #[serde(default)]
    pub app_name: Option<String>,
    pub title: String,
    pub body: String,
    pub canonical_game_id: Option<String>,
    pub progression_mode: Option<String>,
    pub trust_tier: Option<String>,
    pub verification_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon_path: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotificationDispatchReport {
    pub dispatched: bool,
    pub os_toasts_enabled: bool,
    #[serde(default)]
    pub error: Option<String>,
    pub event: NotificationEvent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveGameNotification {
    pub session_key: String,
    pub canonical_game_id: String,
    pub game_title: String,
    pub edition_or_pack: String,
    pub title: String,
    pub body: String,
}

/// Tracks active game sessions so "OneHundo active" fires once per game launch
/// and re-arms cleanly when the game exits.
#[derive(Debug, Default)]
pub struct SessionNotificationTracker {
    active_keys: HashSet<String>,
}

impl SessionNotificationTracker {
    pub fn new() -> Self {
        Self {
            active_keys: HashSet::new(),
        }
    }

    pub fn on_game_active(
        &mut self,
        session_key: &str,
        canonical_game_id: &str,
        game_title: &str,
        edition_or_pack: &str,
    ) -> Option<ActiveGameNotification> {
        let key = session_key.trim();
        if key.is_empty() || !self.active_keys.insert(key.to_string()) {
            return None;
        }
        let clean_title = {
            let t = game_title.trim();
            if t.is_empty() {
                canonical_game_id
            } else {
                t
            }
        };
        let clean_pack = {
            let p = edition_or_pack.trim();
            if p.is_empty() {
                canonical_game_id
            } else {
                p
            }
        };
        Some(ActiveGameNotification {
            session_key: key.to_string(),
            canonical_game_id: canonical_game_id.to_string(),
            game_title: clean_title.to_string(),
            edition_or_pack: clean_pack.to_string(),
            title: "OneHundo active".to_string(),
            body: format!("Tracking {}", clean_title),
        })
    }

    pub fn on_game_inactive(&mut self, session_key: &str) -> bool {
        self.active_keys.remove(session_key.trim())
    }

    /// Re-arm any previously active sessions with prefix `prefix` that are not present in `still_active`.
    pub fn sync_active_prefix(&mut self, prefix: &str, still_active: &HashSet<String>) -> usize {
        let before = self.active_keys.len();
        self.active_keys
            .retain(|k| !k.starts_with(prefix) || still_active.contains(k));
        before.saturating_sub(self.active_keys.len())
    }

    pub fn is_active(&self, session_key: &str) -> bool {
        self.active_keys.contains(session_key.trim())
    }

    pub fn active_count(&self) -> usize {
        self.active_keys.len()
    }
}

/// How long a caller waits for the desktop's notification service. The service may first have to be
/// started by D-Bus, and D-Bus itself sets no limit. Shorter than the 10 s the desktop app waits
/// for a separate daemon's answer (`sync/http.rs`).
const DISPATCH_TIMEOUT: Duration = Duration::from_secs(8);

/// How long an unlock banner stays over a fullscreen game.
const BANNER_TIME: Duration = Duration::from_secs(5);

/// Runs `send` on its own thread and reports its outcome, then runs `after` with what it made.
fn spawn_guarded<T: 'static>(
    send: impl FnOnce() -> Result<T, String> + Send + 'static,
    after: impl FnOnce(T) + Send + 'static,
) -> Receiver<Result<(), String>> {
    let (tx, rx) = mpsc::channel();
    let failed = tx.clone();
    let spawned = thread::Builder::new()
        .name("onehundo-notify".to_string())
        .spawn(move || {
            let result = catch_unwind(AssertUnwindSafe(send))
                .unwrap_or_else(|_| Err("The notification could not be sent.".to_string()));
            match result {
                Ok(sent) => {
                    let _ = tx.send(Ok(()));
                    let _ = catch_unwind(AssertUnwindSafe(move || after(sent)));
                }
                Err(err) => {
                    crate::log_line!("[onehundo-notify-error] {}", err);
                    let _ = tx.send(Err(err));
                }
            }
        });
    if let Err(e) = spawned {
        crate::log_line!("[onehundo-notify-error] no thread for the notification: {}", e);
        let _ = failed.send(Err(format!("The notification could not be sent ({}).", e)));
    }
    rx
}

fn await_dispatch(rx: &Receiver<Result<(), String>>, timeout: Duration) -> Result<(), String> {
    rx.recv_timeout(timeout).unwrap_or_else(|_| {
        let err = "The desktop's notification service did not answer.".to_string();
        crate::log_line!("[onehundo-notify-error] {}", err);
        Err(err)
    })
}

fn is_unlock(kind: &str) -> bool {
    matches!(kind, "achievement_unlock" | "test_notification")
}

/// The notification as it goes over D-Bus. Only unlocks (and the test, which previews one) are
/// shown over fullscreen games or sound; everything else keeps the desktop's defaults.
fn build_notification(
    ev: &NotificationEvent,
    icon: Option<&str>,
    settings: NotificationSettings,
    has_player: bool,
) -> Notification {
    let mut notif = Notification::new();
    notif
        .appname(ev.app_name.as_deref().unwrap_or("OneHundo"))
        .summary(&ev.title)
        .body(&ev.body);
    match icon {
        Some(icon) => notif.icon(icon).image_path(icon),
        None => notif.icon("onehundo"),
    };
    if is_unlock(&ev.kind) {
        if settings.show_over_fullscreen {
            notif
                .urgency(Urgency::Critical)
                .timeout(Timeout::Milliseconds(BANNER_TIME.as_millis() as u32));
        } else {
            notif.urgency(Urgency::Normal);
        }
        // With no player of ours, the desktop may have a sound of its own. Never both.
        #[cfg(all(unix, not(target_os = "macos")))]
        if settings.unlock_sound && !has_player {
            notif.hint(Hint::SoundName("complete".to_string()));
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        let _ = has_player;
    }
    notif
}

pub struct NotificationManager {
    os_toasts_enabled: bool,
    settings: Mutex<NotificationSettings>,
    icon_cache_dir: Mutex<Option<PathBuf>>,
    chime: Arc<Chime>,
    outstanding: Outstanding,
    history: Mutex<VecDeque<NotificationEvent>>,
    max_history: usize,
}

impl NotificationManager {
    pub fn new(os_toasts_enabled: bool) -> Self {
        Self::with_settings(os_toasts_enabled, NotificationSettings::default())
    }

    pub fn with_settings(os_toasts_enabled: bool, settings: NotificationSettings) -> Self {
        Self {
            os_toasts_enabled,
            settings: Mutex::new(settings),
            icon_cache_dir: Mutex::new(None),
            chime: Arc::new(Chime::default()),
            outstanding: Outstanding::default(),
            history: Mutex::new(VecDeque::with_capacity(64)),
            max_history: 64,
        }
    }

    pub fn os_toasts_enabled(&self) -> bool {
        self.os_toasts_enabled
    }

    pub fn settings(&self) -> NotificationSettings {
        *self.settings.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_settings(&self, settings: NotificationSettings) {
        *self.settings.lock().unwrap_or_else(|e| e.into_inner()) = settings;
    }

    pub fn set_icon_cache_dir(&self, dir: PathBuf) {
        *self.icon_cache_dir.lock().unwrap_or_else(|e| e.into_inner()) = Some(dir);
    }

    pub fn icon_cache_dir(&self) -> Option<PathBuf> {
        self.icon_cache_dir
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Resolves a source-matched cached platform icon (`psn` -> PSN, `steam` -> Steam),
    /// returning `None` when the cache dir is unset, the source does not match, or no file exists.
    pub fn resolve_unlock_icon_path(
        &self,
        unlock_source: Option<&str>,
        canonical_game_id: &str,
        canonical_achievement_id: &str,
    ) -> Option<PathBuf> {
        let source = unlock_source?;
        let cache_dir = self.icon_cache_dir()?;
        resolve_source_gated_icon(
            &cache_dir,
            source,
            canonical_game_id,
            canonical_achievement_id,
            IconVariant::Unlocked,
        )
    }

    /// Gives banners and the sound `time` to end by themselves, then takes them down. Called
    /// before the process ends.
    pub fn settle(&self, time: Duration) {
        self.outstanding.settle(time);
    }

    fn icon_asset_for_kind(kind: &str) -> (&'static str, &'static [u8]) {
        match kind {
            "game_active" => ("trophy-active-v1.png", TROPHY_ACTIVE_PNG),
            "trust_downgrade" | "frame_gap" => ("trophy-warning-v1.png", TROPHY_WARNING_PNG),
            _ => ("trophy-unlock-v1.png", TROPHY_UNLOCK_PNG),
        }
    }

    fn cache_dir(name: &str) -> PathBuf {
        if let Ok(xdg) = std::env::var("XDG_CACHE_HOME") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("onehundo").join(name);
            }
        }
        if let Ok(home) = std::env::var("HOME") {
            let trimmed = home.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed)
                    .join(".cache")
                    .join("onehundo")
                    .join(name);
            }
        }
        std::env::temp_dir().join(format!("onehundo-{}", name))
    }

    pub fn ensure_cached_icon_in_dir(dir: &Path, kind: &str) -> Result<PathBuf, String> {
        let (filename, bytes) = Self::icon_asset_for_kind(kind);
        Self::ensure_cached_file(dir, filename, bytes)
    }

    fn ensure_cached_file(dir: &Path, filename: &str, bytes: &[u8]) -> Result<PathBuf, String> {
        fs::create_dir_all(dir)
            .map_err(|e| format!("failed creating notification cache dir {:?}: {}", dir, e))?;
        let target = dir.join(filename);
        if let Ok(meta) = fs::metadata(&target) {
            if meta.len() == bytes.len() as u64 {
                return Ok(target);
            }
        }
        let tmp = dir.join(format!(".{}.{}.tmp", filename, std::process::id()));
        fs::write(&tmp, bytes)
            .map_err(|e| format!("failed writing notification file {:?}: {}", tmp, e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644));
        }
        fs::rename(&tmp, &target)
            .map_err(|e| format!("failed finalizing notification file {:?}: {}", target, e))?;
        Ok(target)
    }

    fn ensure_cached_icon(kind: &str) -> Option<PathBuf> {
        let dir = Self::cache_dir("icons");
        Self::ensure_cached_icon_in_dir(&dir, kind).ok()
    }

    fn effective_icon_for_event(ev: &NotificationEvent) -> Option<PathBuf> {
        if let Some(ref raw) = ev.icon_path {
            let p = PathBuf::from(raw);
            if p.is_file() {
                return Some(p);
            }
        }
        Self::ensure_cached_icon(&ev.kind)
    }

    // Notification metadata mirrors the unlock record field by field; shared by
    // `notify_unlock` and `notify_test_sync`.
    #[allow(clippy::too_many_arguments)]
    fn build_unlock_event(
        kind: &str,
        canonical_game_id: &str,
        game_title: Option<&str>,
        title: &str,
        description: &str,
        mode: ProgressionMode,
        trust: TrustTier,
        verification: VerificationState,
    ) -> NotificationEvent {
        let app_name = game_title
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_string);
        let heading = format!("🏆 {}", title);
        let trust_label = if matches!(trust, TrustTier::VerifiedIntegration | TrustTier::Competitive)
            && verification == VerificationState::Verified
        {
            "Verified"
        } else {
            "Self-reported"
        };
        let trimmed_desc = description.trim();
        let body = if trimmed_desc.is_empty() {
            trust_label.to_string()
        } else {
            format!("{} · {}", trust_label, trimmed_desc)
        };
        NotificationEvent {
            timestamp: now_rfc3339(),
            kind: kind.to_string(),
            app_name,
            title: heading,
            body,
            canonical_game_id: Some(canonical_game_id.to_string()),
            progression_mode: Some(mode.as_str().to_string()),
            trust_tier: Some(trust.as_str().to_string()),
            verification_state: Some(verification.as_str().to_string()),
            icon_path: None,
        }
    }

    pub fn notify_game_active(
        &self,
        canonical_game_id: &str,
        game_title: &str,
        edition_or_pack: &str,
        mode: ProgressionMode,
    ) -> NotificationDispatchReport {
        let clean_title = {
            let t = game_title.trim();
            if t.is_empty() {
                canonical_game_id
            } else {
                t
            }
        };
        // The edition or runtime stays out of the visible text: the notification names only the
        // canonical game title (DESIGN.md §14, §15).
        let _ = edition_or_pack;
        let ev = NotificationEvent {
            timestamp: now_rfc3339(),
            kind: "game_active".to_string(),
            app_name: Some("OneHundo".to_string()),
            title: "OneHundo active".to_string(),
            body: format!("Tracking {}", clean_title),
            canonical_game_id: Some(canonical_game_id.to_string()),
            progression_mode: Some(mode.as_str().to_string()),
            trust_tier: None,
            verification_state: None,
            icon_path: None,
        };
        self.push_and_dispatch_async_report(ev)
    }

    // Notification metadata mirrors the unlock record field by field; public API used by tests.
    #[allow(clippy::too_many_arguments)]
    pub fn notify_unlock(
        &self,
        canonical_game_id: &str,
        game_title: Option<&str>,
        title: &str,
        description: &str,
        _points: u32,
        mode: ProgressionMode,
        trust: TrustTier,
        verification: VerificationState,
    ) {
        let ev = Self::build_unlock_event(
            "achievement_unlock",
            canonical_game_id,
            game_title,
            title,
            description,
            mode,
            trust,
            verification,
        );
        self.push_and_dispatch(ev);
    }

    /// Announces an achievement unlock and attaches a locally cached platform icon path ONLY when
    /// `unlock_source` matches (`psn` -> PSN icon, `steam` -> Steam icon).
    #[allow(clippy::too_many_arguments)]
    pub fn notify_unlock_with_source(
        &self,
        canonical_game_id: &str,
        game_title: Option<&str>,
        canonical_achievement_id: &str,
        title: &str,
        description: &str,
        _points: u32,
        mode: ProgressionMode,
        trust: TrustTier,
        verification: VerificationState,
        unlock_source: Option<&str>,
    ) {
        let icon_path = self
            .resolve_unlock_icon_path(unlock_source, canonical_game_id, canonical_achievement_id)
            .and_then(|p| p.to_str().map(str::to_string));
        let mut ev = Self::build_unlock_event(
            "achievement_unlock",
            canonical_game_id,
            game_title,
            title,
            description,
            mode,
            trust,
            verification,
        );
        ev.icon_path = icon_path;
        self.push_and_dispatch(ev);
    }

    // Notification metadata mirrors the unlock record field by field; public API used by tests.
    #[allow(clippy::too_many_arguments)]
    pub fn notify_test_sync(
        &self,
        canonical_game_id: &str,
        game_title: Option<&str>,
        title: &str,
        description: &str,
        mode: ProgressionMode,
        trust: TrustTier,
        verification: VerificationState,
    ) -> NotificationDispatchReport {
        let ev = Self::build_unlock_event(
            "test_notification",
            canonical_game_id,
            game_title,
            title,
            description,
            mode,
            trust,
            verification,
        );
        self.push_and_dispatch_sync(ev)
    }

    pub fn notify_trust_downgrade(
        &self,
        canonical_game_id: &str,
        from: TrustTier,
        to: TrustTier,
        reason: &str,
    ) {
        let heading = "Fair-play notice: session downgraded".to_string();
        let body = format!(
            "{}: {} -> {} ({}). Local progress preserved.",
            canonical_game_id, from, to, reason
        );
        self.push_and_dispatch(NotificationEvent {
            timestamp: now_rfc3339(),
            kind: "trust_downgrade".to_string(),
            app_name: None,
            title: heading,
            body,
            canonical_game_id: Some(canonical_game_id.to_string()),
            progression_mode: None,
            trust_tier: Some(to.as_str().to_string()),
            verification_state: Some("UNVERIFIED".to_string()),
            icon_path: None,
        });
    }

    pub fn notify_frame_gap(&self, canonical_game_id: &str, gap_count: u64) {
        let heading = "Game Health warning: frame gap detected".to_string();
        let body = format!(
            "{}: {} frame(s) skipped; deterministic evaluation marked incomplete.",
            canonical_game_id, gap_count
        );
        self.push_and_dispatch(NotificationEvent {
            timestamp: now_rfc3339(),
            kind: "frame_gap".to_string(),
            app_name: None,
            title: heading,
            body,
            canonical_game_id: Some(canonical_game_id.to_string()),
            progression_mode: None,
            trust_tier: None,
            verification_state: None,
            icon_path: None,
        });
    }

    /// Returns the handle of a banner that has to be taken down again.
    fn dispatch_os_notification(
        ev: &NotificationEvent,
        settings: NotificationSettings,
        chime: &Chime,
        outstanding: &Outstanding,
    ) -> Result<Option<NotificationHandle>, String> {
        let mut has_player = false;
        if is_unlock(&ev.kind) && settings.unlock_sound {
            let players = chime::find_players(std::env::var_os("PATH").as_deref());
            if !players.is_empty() {
                match Self::ensure_cached_file(&Self::cache_dir("sounds"), chime::WAV_FILE, chime::WAV) {
                    Ok(wav) => {
                        has_player = true;
                        chime.play(players, wav, outstanding);
                    }
                    Err(e) => crate::log_line!("[onehundo-chime] no sound: {}", e),
                }
            }
        }

        let icon_path = Self::effective_icon_for_event(ev);
        let icon = icon_path.as_deref().and_then(Path::to_str);
        let notif = build_notification(ev, icon, settings, has_player);
        match notif.show() {
            // Plasma, GNOME and (by default) swaync never expire a critical notification, whatever
            // its timeout says: it would stay over the game until dismissed.
            Ok(handle) => Ok((notif.timeout != Timeout::Default).then_some(handle)),
            Err(dbus_err) => {
                // Fallback to notify-send CLI when running in environments without zbus support.
                // Normal urgency: there is no handle to take a critical banner down with.
                let app_name = ev.app_name.as_deref().unwrap_or("OneHundo");
                match Self::run_notify_send(icon_path.as_deref(), app_name, &ev.title, &ev.body) {
                    Ok(()) => Ok(None),
                    Err(cli_err) => Err(format!("notify-rust: {}; {}", dbus_err, cli_err)),
                }
            }
        }
    }

    fn run_notify_send(
        icon_path: Option<&Path>,
        app_name: &str,
        title: &str,
        body: &str,
    ) -> Result<(), String> {
        let mut args = vec![format!("--app-name={}", app_name)];
        if let Some(icon_str) = icon_path.and_then(Path::to_str) {
            args.push(format!("--icon={}", icon_str));
        }
        args.push(title.to_string());
        args.push(body.to_string());
        let out = Command::new("notify-send")
            .args(&args)
            .output()
            .map_err(|e| format!("failed launching notify-send: {}", e))?;
        if out.status.success() {
            Ok(())
        } else {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let detail = if stderr.is_empty() {
                format!("exit status {}", out.status)
            } else {
                format!("exit status {}: {}", out.status, stderr)
            };
            Err(format!("notify-send failed ({})", detail))
        }
    }

    fn record_history(&self, ev: NotificationEvent) {
        if let Ok(mut hist) = self.history.lock() {
            if hist.len() >= self.max_history {
                hist.pop_front();
            }
            hist.push_back(ev);
        }
    }

    /// Sends the toast on its own thread. Every failure, a panic in the D-Bus stack included, is
    /// logged there and handed to the receiver; none reaches the caller's thread.
    fn spawn_dispatch(&self, ev: &NotificationEvent) -> Receiver<Result<(), String>> {
        let (ev, settings) = (ev.clone(), self.settings());
        let (chime, outstanding) = (Arc::clone(&self.chime), self.outstanding.clone());
        let (running, held) = (outstanding.begin(), outstanding.clone());
        spawn_guarded(
            move || Self::dispatch_os_notification(&ev, settings, &chime, &outstanding),
            move |banner| {
                let _running = running;
                if let Some(banner) = banner {
                    held.hold(BANNER_TIME);
                    #[cfg(all(unix, not(target_os = "macos")))]
                    banner.close();
                    #[cfg(not(all(unix, not(target_os = "macos"))))]
                    drop(banner);
                }
            },
        )
    }

    fn push_and_dispatch(&self, ev: NotificationEvent) {
        let _ = self.push_and_dispatch_async_report(ev);
    }

    fn push_and_dispatch_async_report(&self, ev: NotificationEvent) -> NotificationDispatchReport {
        crate::log_line!("[onehundo-notify] {}: {}", ev.title, ev.body);
        if self.os_toasts_enabled {
            drop(self.spawn_dispatch(&ev));
        }
        self.record_history(ev.clone());
        NotificationDispatchReport {
            dispatched: self.os_toasts_enabled,
            os_toasts_enabled: self.os_toasts_enabled,
            error: None,
            event: ev,
        }
    }

    /// Waits for the outcome, but never longer than `DISPATCH_TIMEOUT`.
    fn push_and_dispatch_sync(&self, ev: NotificationEvent) -> NotificationDispatchReport {
        crate::log_line!("[onehundo-notify] {}: {}", ev.title, ev.body);
        let (dispatched, error) = if self.os_toasts_enabled {
            match await_dispatch(&self.spawn_dispatch(&ev), DISPATCH_TIMEOUT) {
                Ok(()) => (true, None),
                Err(err) => (false, Some(err)),
            }
        } else {
            (false, None)
        };
        self.record_history(ev.clone());
        NotificationDispatchReport {
            dispatched,
            os_toasts_enabled: self.os_toasts_enabled,
            error,
            event: ev,
        }
    }

    pub fn recent(&self) -> Vec<NotificationEvent> {
        self.history
            .lock()
            .map(|h| h.iter().cloned().collect())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::icons::{cache_icon_bytes, IconPlatform};

    #[test]
    fn session_notification_tracker_deduplicates_and_rearms_on_exit() {
        let mut tracker = SessionNotificationTracker::new();
        let first = tracker.on_game_active(
            "game:nintendo.oot",
            "nintendo.oot",
            "The Legend of Zelda: Ocarina of Time",
            "nintendo.oot.longshot.pc",
        );
        let first = first.expect("first activation must fire");
        assert_eq!(first.title, "OneHundo active");
        assert_eq!(
            first.body,
            "Tracking The Legend of Zelda: Ocarina of Time"
        );

        // Repeated poll ticks while game remains active must not fire again.
        assert!(tracker
            .on_game_active(
                "game:nintendo.oot",
                "nintendo.oot",
                "The Legend of Zelda: Ocarina of Time",
                "nintendo.oot.longshot.pc",
            )
            .is_none());
        assert_eq!(tracker.active_count(), 1);

        // Exiting the game re-arms the notification.
        assert!(tracker.on_game_inactive("game:nintendo.oot"));
        assert!(!tracker.is_active("game:nintendo.oot"));

        let relaunched = tracker.on_game_active(
            "game:nintendo.oot",
            "nintendo.oot",
            "The Legend of Zelda: Ocarina of Time",
            "nintendo.oot.longshot.pc",
        );
        assert!(relaunched.is_some());
    }

    #[test]
    fn sync_active_prefix_only_clears_missing_sessions_with_matching_prefix() {
        let mut tracker = SessionNotificationTracker::new();
        assert!(tracker
            .on_game_active("proc:sony.bloodborne", "sony.bloodborne", "Bloodborne", "bbport")
            .is_some());
        assert!(tracker
            .on_game_active("session:s1", "nintendo.sm64", "Super Mario 64", "sm64")
            .is_some());

        let still_running: HashSet<String> = HashSet::new();
        let removed = tracker.sync_active_prefix("proc:", &still_running);
        assert_eq!(removed, 1);
        assert!(!tracker.is_active("proc:sony.bloodborne"));
        assert!(tracker.is_active("session:s1"));
    }

    #[test]
    fn notify_game_active_records_event_without_os_dispatch_when_disabled() {
        let mgr = NotificationManager::new(false);
        let report = mgr.notify_game_active(
            "sony.bloodborne",
            "Bloodborne",
            "PS4 / shadPS4",
            ProgressionMode::Standard,
        );
        assert!(!report.dispatched);
        assert!(!report.os_toasts_enabled);
        assert_eq!(report.event.kind, "game_active");
        assert_eq!(report.event.app_name.as_deref(), Some("OneHundo"));
        assert_eq!(report.event.title, "OneHundo active");
        assert_eq!(report.event.body, "Tracking Bloodborne");
        assert_eq!(mgr.recent().len(), 1);
    }

    #[test]
    fn a_panic_while_sending_becomes_an_error() {
        let rx = spawn_guarded(|| -> Result<(), String> { panic!("D-Bus runtime could not start") }, |_| ());
        assert!(await_dispatch(&rx, Duration::from_secs(5)).is_err());
    }

    #[test]
    fn a_failure_while_sending_is_reported_as_is() {
        let rx = spawn_guarded(|| Err::<(), _>("no notification service".to_string()), |_| ());
        assert_eq!(
            await_dispatch(&rx, Duration::from_secs(5)),
            Err("no notification service".to_string())
        );
    }

    #[test]
    fn a_service_that_never_answers_does_not_hold_the_caller() {
        let (release, held) = mpsc::channel::<()>();
        let rx = spawn_guarded(move || {
            let _ = held.recv();
            Ok(())
        }, |_| ());
        let err = await_dispatch(&rx, Duration::from_millis(50)).unwrap_err();
        assert!(err.contains("did not answer"), "{err}");
        // The late answer goes nowhere and breaks nothing.
        drop(rx);
        drop(release);
    }

    #[test]
    fn taking_the_banner_down_never_delays_or_fails_the_answer() {
        let (release, held) = mpsc::channel::<()>();
        let rx = spawn_guarded(
            || Ok(7),
            move |sent| {
                assert_eq!(sent, 7);
                let _ = held.recv();
                panic!("the notification service went away");
            },
        );
        assert_eq!(await_dispatch(&rx, Duration::from_secs(5)), Ok(()));
        drop(release);
    }

    fn event(kind: &str) -> NotificationEvent {
        NotificationEvent {
            kind: kind.to_string(),
            ..NotificationManager::build_unlock_event(
                kind,
                "sony.bloodborne",
                Some("Bloodborne"),
                "Yharnam Sunrise",
                "Finish the game",
                ProgressionMode::Standard,
                TrustTier::Local,
                VerificationState::Unverified,
            )
        }
    }

    fn built(kind: &str, over_fullscreen: bool, sound: bool, has_player: bool) -> Notification {
        let settings = NotificationSettings {
            show_over_fullscreen: over_fullscreen,
            unlock_sound: sound,
        };
        build_notification(&event(kind), Some("/icon.png"), settings, has_player)
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn hints(notif: &Notification) -> Vec<Hint> {
        notif.hints.iter().cloned().collect()
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn unlocks_over_fullscreen_are_critical_with_a_timeout() {
        for kind in ["achievement_unlock", "test_notification"] {
            let shown = built(kind, true, true, true);
            assert!(hints(&shown).contains(&Hint::Urgency(Urgency::Critical)), "{kind}");
            assert_eq!(Urgency::Critical as u8, 2);
            assert_eq!(shown.timeout, Timeout::Milliseconds(5000), "{kind}");
            assert_eq!((shown.appname.as_str(), shown.body.as_str()), ("Bloodborne", "Self-reported · Finish the game"));

            let normal = built(kind, false, true, true);
            assert!(hints(&normal).contains(&Hint::Urgency(Urgency::Normal)), "{kind}");
            assert!(!hints(&normal).contains(&Hint::Urgency(Urgency::Critical)), "{kind}");
            assert_eq!(Urgency::Normal as u8, 1);
            assert_eq!(normal.timeout, Timeout::Default, "{kind}");
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn other_notifications_never_cover_the_game_or_sound() {
        for kind in ["game_active", "trust_downgrade", "frame_gap"] {
            let notif = built(kind, true, true, false);
            assert_eq!(hints(&notif), [Hint::ImagePath("/icon.png".to_string())], "{kind}");
            assert_eq!(notif.timeout, Timeout::Default, "{kind}");
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn the_desktops_sound_stands_in_only_when_no_player_is_found() {
        let named = Hint::SoundName("complete".to_string());
        assert!(hints(&built("achievement_unlock", true, true, false)).contains(&named));
        assert!(!hints(&built("achievement_unlock", true, true, true)).contains(&named), "never two sounds");
        assert!(!hints(&built("achievement_unlock", true, false, false)).contains(&named), "turned off");
    }

    #[test]
    fn source_gated_unlock_notifications_attach_matching_cached_icons_only() {
        let temp_dir = std::env::temp_dir().join(format!(
            "onehundo-notify-gated-icons-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);
        let cache_dir = crate::icons::icon_cache_dir(&temp_dir);

        let psn_icon = cache_icon_bytes(
            &cache_dir,
            IconPlatform::Psn,
            "sony.bloodborne",
            "0",
            IconVariant::Unlocked,
            TROPHY_UNLOCK_PNG,
            Some("image/png"),
        )
        .unwrap();
        let steam_icon = cache_icon_bytes(
            &cache_dir,
            IconPlatform::Steam,
            "bandai_namco.dark_souls_3",
            "ACH_00",
            IconVariant::Unlocked,
            TROPHY_UNLOCK_PNG,
            Some("image/png"),
        )
        .unwrap();

        let mgr = NotificationManager::new(false);
        mgr.set_icon_cache_dir(cache_dir);

        // Matching PSN unlock uses cached PSN icon.
        mgr.notify_unlock_with_source(
            "sony.bloodborne",
            Some("Bloodborne"),
            "0",
            "Bloodborne",
            "All trophies acquired",
            0,
            ProgressionMode::Standard,
            TrustTier::Local,
            VerificationState::Verified,
            Some("psn"),
        );
        // Matching Steam unlock uses cached Steam icon.
        mgr.notify_unlock_with_source(
            "bandai_namco.dark_souls_3",
            Some("Dark Souls III"),
            "ACH_00",
            "The Dark Soul",
            "Acquire all achievements",
            0,
            ProgressionMode::Standard,
            TrustTier::Local,
            VerificationState::Verified,
            Some("steam"),
        );
        // Non-PSN / non-Steam sources never receive platform icons.
        mgr.notify_unlock_with_source(
            "sony.bloodborne",
            Some("Bloodborne"),
            "0",
            "Bloodborne",
            "All trophies acquired",
            0,
            ProgressionMode::Standard,
            TrustTier::VerifiedIntegration,
            VerificationState::Verified,
            Some("bbport"),
        );
        mgr.notify_unlock_with_source(
            "sony.bloodborne",
            Some("Bloodborne"),
            "0",
            "Bloodborne",
            "All trophies acquired",
            0,
            ProgressionMode::Standard,
            TrustTier::VerifiedIntegration,
            VerificationState::Verified,
            Some("onehundo_trusted"),
        );
        mgr.notify_unlock_with_source(
            "bandai_namco.dark_souls_3",
            Some("Dark Souls III"),
            "ACH_00",
            "The Dark Soul",
            "Acquire all achievements",
            0,
            ProgressionMode::Standard,
            TrustTier::Local,
            VerificationState::Unverified,
            Some("psn"),
        );

        let recent = mgr.recent();
        assert_eq!(recent.len(), 5);
        assert_eq!(
            recent[0].icon_path.as_deref(),
            psn_icon.to_str()
        );
        assert_eq!(
            recent[1].icon_path.as_deref(),
            steam_icon.to_str()
        );
        assert_eq!(recent[2].icon_path, None);
        assert_eq!(recent[3].icon_path, None);
        assert_eq!(recent[4].icon_path, None);

        // `build_notification` and `effective_icon_for_event` carry the resolved icon path cleanly
        // when present and fall back to generic trophy-unlock PNG when None or deleted.
        let chosen = NotificationManager::effective_icon_for_event(&recent[0]).unwrap();
        assert_eq!(chosen, psn_icon);
        let built_psn = build_notification(
            &recent[0],
            chosen.to_str(),
            NotificationSettings::default(),
            true,
        );
        assert_eq!(built_psn.icon, psn_icon.to_str().unwrap());
        #[cfg(all(unix, not(target_os = "macos")))]
        assert!(hints(&built_psn).contains(&Hint::ImagePath(psn_icon.to_str().unwrap().to_string())));

        let fallback = NotificationManager::effective_icon_for_event(&recent[2]).unwrap();
        assert_ne!(fallback, psn_icon);
        assert_eq!(
            fallback.file_name().and_then(|s| s.to_str()),
            Some("trophy-unlock-v1.png")
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn notification_icons_materialize_valid_pngs_idempotently() {
        let temp_dir = std::env::temp_dir().join(format!(
            "onehundo-notify-icon-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&temp_dir);

        let png_magic = b"\x89PNG\r\n\x1a\n";
        let kinds = [
            ("achievement_unlock", "trophy-unlock-v1.png"),
            ("test_notification", "trophy-unlock-v1.png"),
            ("game_active", "trophy-active-v1.png"),
            ("trust_downgrade", "trophy-warning-v1.png"),
            ("frame_gap", "trophy-warning-v1.png"),
        ];

        for (kind, expected_name) in kinds {
            let path = NotificationManager::ensure_cached_icon_in_dir(&temp_dir, kind)
                .expect("materializing embedded PNG should succeed");
            assert_eq!(path.file_name().and_then(|s| s.to_str()), Some(expected_name));
            let bytes = fs::read(&path).expect("icon PNG should be readable");
            assert!(bytes.starts_with(png_magic), "invalid PNG header for {}", kind);
            assert!(bytes.len() > 512, "unexpectedly small PNG for {}", kind);

            // Second call is idempotent and preserves the exact path and bytes.
            let second = NotificationManager::ensure_cached_icon_in_dir(&temp_dir, kind)
                .expect("idempotent cache hit should succeed");
            assert_eq!(second, path);
        }

        let _ = fs::remove_dir_all(&temp_dir);
    }

    #[test]
    fn unlock_event_body_labels_verified_vs_self_reported() {
        let verified = NotificationManager::build_unlock_event(
            "achievement_unlock",
            "sony.bloodborne",
            Some("Bloodborne"),
            "Father Gascoigne",
            "Defeat Father Gascoigne",
            ProgressionMode::Standard,
            TrustTier::VerifiedIntegration,
            VerificationState::Verified,
        );
        assert_eq!(verified.app_name.as_deref(), Some("Bloodborne"));
        assert_eq!(verified.body, "Verified · Defeat Father Gascoigne");
        assert!(!verified.body.contains("Self-reported"));

        let self_reported = NotificationManager::build_unlock_event(
            "achievement_unlock",
            "nintendo.oot",
            Some("The Legend of Zelda: Ocarina of Time"),
            "Deku Tree",
            "Clear Inside the Deku Tree",
            ProgressionMode::Standard,
            TrustTier::Local,
            VerificationState::Unverified,
        );
        assert_eq!(self_reported.body, "Self-reported · Clear Inside the Deku Tree");
        assert!(!self_reported.body.contains("Verified"));
        assert!(!self_reported.app_name.as_deref().unwrap_or("").contains("Longshot"));

        let empty_desc = NotificationManager::build_unlock_event(
            "achievement_unlock",
            "sony.bloodborne",
            Some("Bloodborne"),
            "Hunter",
            "   ",
            ProgressionMode::Standard,
            TrustTier::VerifiedIntegration,
            VerificationState::Unverified,
        );
        assert_eq!(empty_desc.body, "Self-reported");
    }
}
