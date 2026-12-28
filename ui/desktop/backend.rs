use crate::core::autostart::{
    default_autostart_file_path, is_autostart_enabled, preferred_launch_executable,
    set_autostart_enabled,
};
use crate::core::config::{
    bundled_packs_dirs, desktop_default_config, load_or_init_config, save_config, save_credentials, Credentials,
    NotificationSettings,
};
use crate::core::engine::DaemonEngine;
use crate::core::lockfile::{default_lock_path, InstanceLock};
use crate::core::runner::{start_daemon_runtime, DaemonRuntimeHandles};
use crate::core::takeover::{acquire_or_replace, Takeover};
use crate::core::types::ProgressionMode;
use crate::diagnostics::GameHealthSnapshot;
use crate::packs::bundled::refresh_data_packs;
use crate::core::config::load_credentials;
use crate::sync::http::http_request;
use crate::ui::desktop::profile_cache::{fetch_remote, load_cached, save_cached, ProfileSummary};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

#[derive(Debug, Clone)]
pub struct BackendActionResult {
    pub message: String,
    pub is_error: bool,
}

enum BackendKind {
    Embedded {
        engine: Arc<DaemonEngine>,
        runtime: Mutex<Option<DaemonRuntimeHandles>>,
        _lock: InstanceLock,
    },
    Attached {
        base_url: String,
        config_dir: PathBuf,
        device_name: String,
    },
}

pub struct DesktopBackend {
    kind: BackendKind,
    autostart_path: PathBuf,
}

impl DesktopBackend {
    pub fn connect_or_start_embedded() -> Result<Self, String> {
        let mut cfg = desktop_default_config();
        // The desktop always uses the default data dir: keep its packs current (protocol decision 0006).
        cfg.remote_pack_updates = true;
        let lock_path = default_lock_path(&cfg.socket_path);
        let autostart_path = default_autostart_file_path();

        let base_url = format!("http://{}", cfg.health_bind_addr);

        match acquire_or_replace(&lock_path, &base_url, env!("CARGO_PKG_VERSION"))? {
            Takeover::Acquired(lock) => {
                refresh_data_packs(&bundled_packs_dirs(), &cfg.data_dir.join("packs"));
                let engine = DaemonEngine::initialize(cfg)?;
                let shutdown = Arc::new(AtomicBool::new(false));
                let runtime = start_daemon_runtime(Arc::clone(&engine), true, shutdown, None)?;
                Ok(Self {
                    kind: BackendKind::Embedded {
                        engine,
                        runtime: Mutex::new(Some(runtime)),
                        _lock: lock,
                    },
                    autostart_path,
                })
            }
            Takeover::Attach => {
                // The daemon that is running reads them when it next starts.
                refresh_data_packs(&bundled_packs_dirs(), &cfg.data_dir.join("packs"));
                Ok(Self {
                    kind: BackendKind::Attached {
                        base_url,
                        config_dir: cfg.config_dir,
                        device_name: cfg.device_name,
                    },
                    autostart_path,
                })
            }
        }
    }

    /// Creates a backend wired directly to an in-memory/temp engine for unit & integration tests.
    pub fn from_test_engine(engine: Arc<DaemonEngine>, autostart_path: PathBuf) -> Result<Self, String> {
        let lock_path = default_lock_path(&engine.config.socket_path);
        let lock = InstanceLock::acquire(&lock_path)
            .map_err(|e| format!("test lock error: {:?}", e))?;
        Ok(Self {
            kind: BackendKind::Embedded {
                engine,
                runtime: Mutex::new(None),
                _lock: lock,
            },
            autostart_path,
        })
    }

    pub fn is_embedded(&self) -> bool {
        matches!(self.kind, BackendKind::Embedded { .. })
    }

    pub fn device_name(&self) -> &str {
        match &self.kind {
            BackendKind::Embedded { engine, .. } => &engine.config.device_name,
            BackendKind::Attached { device_name, .. } => device_name,
        }
    }

    pub fn platform_url(&self, snapshot: Option<&GameHealthSnapshot>) -> String {
        if let Some(s) = snapshot {
            if let Some(ref url) = s.platform_url {
                if !url.trim().is_empty() {
                    return url.clone();
                }
            }
        }
        match &self.kind {
            BackendKind::Embedded { engine, .. } => engine
                .config
                .platform_url
                .clone()
                .unwrap_or_else(|| "https://onehundo.org".to_string()),
            BackendKind::Attached { .. } => std::env::var("ONEHUNDO_PLATFORM_URL")
                .ok()
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "https://onehundo.org".to_string()),
        }
    }

    pub fn fetch_snapshot(&self) -> Result<GameHealthSnapshot, String> {
        match &self.kind {
            BackendKind::Embedded { engine, .. } => engine.health_snapshot(),
            BackendKind::Attached { base_url, .. } => {
                let resp = http_request("GET", &format!("{}/health", base_url), None, None, None)?;
                if resp.status >= 300 {
                    return Err(format!("Daemon health error ({}): {}", resp.status, resp.body));
                }
                serde_json::from_str::<GameHealthSnapshot>(&resp.body)
                    .map_err(|e| format!("Invalid daemon health JSON: {}", e))
            }
        }
    }

    pub fn set_tracking_paused(&self, paused: bool) -> Result<bool, String> {
        match &self.kind {
            BackendKind::Embedded { engine, .. } => Ok(engine.set_tracking_paused(paused)),
            BackendKind::Attached { base_url, .. } => {
                let body = serde_json::json!({ "paused": paused }).to_string();
                let resp = http_request(
                    "POST",
                    &format!("{}/session/pause", base_url),
                    None,
                    Some(&body),
                    None,
                )?;
                if resp.status >= 300 {
                    return Err(format!("Pause request failed ({}): {}", resp.status, resp.body));
                }
                let v: serde_json::Value =
                    serde_json::from_str(&resp.body).unwrap_or(serde_json::Value::Null);
                Ok(v["tracking_paused"].as_bool().unwrap_or(paused))
            }
        }
    }

    pub fn set_progression_mode(&self, mode: ProgressionMode) -> Result<(), String> {
        match &self.kind {
            BackendKind::Embedded { engine, .. } => {
                let _ = engine.set_progression_mode(None, mode);
                Ok(())
            }
            BackendKind::Attached { base_url, .. } => {
                let body = serde_json::json!({ "mode": mode.as_str() }).to_string();
                let resp = http_request(
                    "POST",
                    &format!("{}/session/mode", base_url),
                    None,
                    Some(&body),
                    None,
                )?;
                if resp.status >= 300 {
                    return Err(format!("Mode update failed ({}): {}", resp.status, resp.body));
                }
                Ok(())
            }
        }
    }

    /// The test notification as a job for a worker thread: sending waits on the desktop's
    /// notification service, so the window's thread must not do it. The job holds the engine but
    /// not the instance lock, so one still running never keeps a restarted app from taking it.
    pub fn test_notification_job(&self) -> impl FnOnce() -> Result<String, String> + Send + 'static {
        enum Target {
            Engine(Arc<DaemonEngine>),
            Daemon(String),
        }
        let target = match &self.kind {
            BackendKind::Embedded { engine, .. } => Target::Engine(Arc::clone(engine)),
            BackendKind::Attached { base_url, .. } => Target::Daemon(base_url.clone()),
        };
        move || match target {
            Target::Engine(engine) => {
                let report = engine.trigger_test_notification(None, None, None, None);
                if let Some(err) = report.error {
                    Err(format!("Test notification failed: {}", err))
                } else if report.dispatched {
                    Ok(format!(
                        "Sent test notification: {} — {}",
                        report.event.title, report.event.body
                    ))
                } else {
                    Ok("Preview notification logged (OS toasts disabled)".to_string())
                }
            }
            Target::Daemon(base_url) => {
                let resp = http_request(
                    "POST",
                    &format!("{}/notify-test", base_url),
                    None,
                    Some("{}"),
                    None,
                )?;
                if resp.status >= 300 {
                    let reason = serde_json::from_str::<serde_json::Value>(&resp.body)
                        .ok()
                        .and_then(|v| v["error"].as_str().map(str::to_string))
                        .unwrap_or_else(|| format!("HTTP {}", resp.status));
                    return Err(format!("Test notification failed: {}", reason));
                }
                Ok("Test notification sent".to_string())
            }
        }
    }

    pub fn set_notification_settings(&self, settings: NotificationSettings) -> Result<(), String> {
        match &self.kind {
            BackendKind::Embedded { engine, .. } => engine.set_notification_settings(settings),
            BackendKind::Attached { base_url, .. } => {
                let body = serde_json::json!(settings).to_string();
                let resp = http_request(
                    "POST",
                    &format!("{}/notifications/settings", base_url),
                    None,
                    Some(&body),
                    None,
                )?;
                if resp.status >= 300 {
                    return Err(format!("Could not save the setting (HTTP {})", resp.status));
                }
                Ok(())
            }
        }
    }

    pub fn add_game_folder(
        &self,
        canonical_game_id: Option<String>,
        path: &Path,
    ) -> Result<(), String> {
        match &self.kind {
            BackendKind::Embedded { engine, .. } => {
                engine.add_watch_override(canonical_game_id, path)?;
                let _ = engine.poll_watched_observation_dirs();
                Ok(())
            }
            BackendKind::Attached { base_url, .. } => {
                let body = serde_json::json!({
                    "canonical_game_id": canonical_game_id,
                    "path": path.display().to_string(),
                })
                .to_string();
                let resp = http_request(
                    "POST",
                    &format!("{}/watches", base_url),
                    None,
                    Some(&body),
                    None,
                )?;
                if resp.status >= 300 {
                    return Err(format!("Could not add folder ({}): {}", resp.status, resp.body));
                }
                let _ = http_request(
                    "POST",
                    &format!("{}/watches/poll", base_url),
                    None,
                    Some("{}"),
                    None,
                );
                Ok(())
            }
        }
    }

    pub fn remove_game_folder(&self, path: &Path) -> Result<bool, String> {
        match &self.kind {
            BackendKind::Embedded { engine, .. } => engine.remove_watch_override(path),
            BackendKind::Attached { base_url, .. } => {
                let body = serde_json::json!({ "path": path.display().to_string() }).to_string();
                let resp = http_request(
                    "POST",
                    &format!("{}/watches/remove", base_url),
                    None,
                    Some(&body),
                    None,
                )?;
                if resp.status >= 300 {
                    return Err(format!("Could not remove folder ({}): {}", resp.status, resp.body));
                }
                Ok(true)
            }
        }
    }

    pub fn sync_now(&self) -> Result<String, String> {
        match &self.kind {
            BackendKind::Embedded { engine, .. } => {
                let res = engine.sync_now()?;
                Ok(format!("Synced {} event(s)", res.synced_count))
            }
            BackendKind::Attached { base_url, .. } => {
                let resp = http_request(
                    "POST",
                    &format!("{}/sync-now", base_url),
                    None,
                    Some("{}"),
                    None,
                )?;
                if resp.status >= 300 {
                    return Err(format!("Cloud sync failed ({}): {}", resp.status, resp.body));
                }
                let v: serde_json::Value =
                    serde_json::from_str(&resp.body).unwrap_or(serde_json::Value::Null);
                let count = v["synced_count"].as_u64().unwrap_or(0);
                Ok(format!("Synced {} event(s)", count))
            }
        }
    }

    pub fn save_account(
        &self,
        api_key: String,
        username: Option<String>,
    ) -> Result<(), String> {
        let trimmed = api_key.trim().to_string();
        if trimmed.is_empty() {
            return Err("API key must not be empty".to_string());
        }
        match &self.kind {
            BackendKind::Embedded { engine, .. } => {
                engine.set_account_credentials(Some(trimmed), username, false)?;
                Ok(())
            }
            BackendKind::Attached {
                base_url,
                config_dir,
                ..
            } => {
                let body = serde_json::json!({
                    "api_key": trimmed,
                    "username": username,
                    "sign_out": false,
                })
                .to_string();
                if let Ok(resp) = http_request(
                    "POST",
                    &format!("{}/auth/credentials", base_url),
                    None,
                    Some(&body),
                    None,
                ) {
                    if resp.status < 300 {
                        return Ok(());
                    }
                }
                // Fallback for older daemon instance: save directly 0600
                let creds = Credentials {
                    api_key: Some(trimmed),
                    device_id: None,
                    device_token: None,
                };
                save_credentials(config_dir, &creds)?;
                // The name goes with the key, or the account would show without one.
                let mut cfg = load_or_init_config(config_dir)?;
                cfg.account_username = username;
                save_config(config_dir, &cfg)
            }
        }
    }

    pub fn sign_out(&self) -> Result<(), String> {
        match &self.kind {
            BackendKind::Embedded { engine, .. } => {
                engine.set_account_credentials(None, None, true)?;
                Ok(())
            }
            BackendKind::Attached {
                base_url,
                config_dir,
                ..
            } => {
                let body = serde_json::json!({ "sign_out": true }).to_string();
                if let Ok(resp) = http_request(
                    "POST",
                    &format!("{}/auth/credentials", base_url),
                    None,
                    Some(&body),
                    None,
                ) {
                    if resp.status < 300 {
                        return Ok(());
                    }
                }
                save_credentials(config_dir, &Credentials::default())
            }
        }
    }

    pub fn is_launch_at_login(&self) -> bool {
        is_autostart_enabled(&self.autostart_path)
    }

    pub fn set_launch_at_login(&self, enabled: bool) -> Result<bool, String> {
        let exec = preferred_launch_executable();
        set_autostart_enabled(&self.autostart_path, enabled, &exec, true)
    }

    pub fn cached_profile(&self) -> Option<ProfileSummary> {
        let data_dir = match &self.kind {
            BackendKind::Embedded { engine, .. } => engine.config.data_dir.clone(),
            BackendKind::Attached { .. } => desktop_default_config().data_dir,
        };
        load_cached(&data_dir)
    }

    pub fn fetch_and_cache_profile(&self, snapshot: Option<&GameHealthSnapshot>) -> Result<ProfileSummary, String> {
        let (config_dir, data_dir) = match &self.kind {
            BackendKind::Embedded { engine, .. } => (
                engine.config.config_dir.clone(),
                engine.config.data_dir.clone(),
            ),
            BackendKind::Attached { config_dir, .. } => (
                config_dir.clone(),
                desktop_default_config().data_dir,
            ),
        };
        let creds = load_credentials(&config_dir);
        let token = creds
            .api_key
            .or(creds.device_token)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| "Not signed in".to_string())?;
        let url = self.platform_url(snapshot);
        let summary = fetch_remote(&url, &token)?;
        let _ = save_cached(&data_dir, &summary);
        Ok(summary)
    }

    pub fn shutdown(&self) {
        if let BackendKind::Embedded { ref runtime, .. } = self.kind {
            if let Ok(mut guard) = runtime.lock() {
                if let Some(rt) = guard.take() {
                    rt.shutdown_and_join();
                }
            }
        }
    }
}
