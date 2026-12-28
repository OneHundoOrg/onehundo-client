use crate::core::config::{bundled_packs_dirs, default_data_dir, replace_api_key, DaemonConfig, WatchedObservationDir};
use crate::core::engine::DaemonEngine;
use crate::core::lockfile::{default_lock_path, InstanceLock, LockAcquireError};
use crate::core::runner::start_daemon_runtime;
use crate::core::types::ProgressionMode;
use crate::packs::bundled::refresh_data_packs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

static SIGNAL_STOP: AtomicBool = AtomicBool::new(false);

#[cfg(unix)]
extern "C" fn handle_shutdown_signal(_sig: i32) {
    SIGNAL_STOP.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install_signal_handlers() {
    const SIGINT: i32 = 2;
    const SIGTERM: i32 = 15;
    extern "C" {
        fn signal(sig: i32, handler: extern "C" fn(i32)) -> usize;
    }
    unsafe {
        signal(SIGINT, handle_shutdown_signal);
        signal(SIGTERM, handle_shutdown_signal);
    }
}

#[cfg(windows)]
unsafe extern "system" fn handle_console_ctrl(_ctrl_type: u32) -> i32 {
    SIGNAL_STOP.store(true, Ordering::SeqCst);
    1
}

#[cfg(windows)]
fn install_signal_handlers() {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;
    unsafe {
        SetConsoleCtrlHandler(Some(handle_console_ctrl), 1);
    }
}

#[cfg(not(any(unix, windows)))]
fn install_signal_handlers() {}

fn print_version() {
    crate::out_line!("onehundod v{}", env!("CARGO_PKG_VERSION"));
}

fn print_help() {
    crate::out_line!(
        "onehundod v{} - OneHundo Local Daemon\n\n\
         OPTIONS:\n\
         \t--socket <path>           Unix socket path (default: $XDG_RUNTIME_DIR/onehundo.sock or /tmp/onehundo.sock)\n\
         \t--lock-file <path>        Single-instance lockfile path (default: $XDG_RUNTIME_DIR/onehundod.lock)\n\
         \t--config-dir <path>       Config directory (default: ~/.config/onehundo)\n\
         \t--data-dir <path>         Data/SQLite directory (default: ~/.local/share/onehundo)\n\
         \t--pack <file.onehundo>    Load a specific .onehundo pack file\n\
         \t--packs-dir <path>        Additional directory to scan for .onehundo packs\n\
         \t--watch-dir <path>        Directory to watch for Plane C external observation exports\n\
         \t--watch-interval-ms <n>   Observation directory poll interval in ms (default: 5000)\n\
         \t--watch-debounce-ms <n>   Save-file change settle debounce in ms (default: 500)\n\
         \t--retroarch-addr <addr>   RetroArch UDP network cmd addr (default: 127.0.0.1:55355, 'none' to disable)\n\
         \t--mode <mode>             Initial progression mode: STANDARD, ENCORE, or SPECTATOR\n\
         \t--health-addr <addr>      Game Health HTTP bind addr (default: 127.0.0.1:19850, 'none' to disable)\n\
         \t--platform-url <url>      onehundo-platform base URL (e.g. https://onehundo.org)\n\
         \t--api-key <key>           Save API key into credentials.json (never logged)\n\
         \t--sync-interval-ms <n>    Background sync interval in ms (default: 2500)\n\
         \t--no-notify               Disable OS desktop notifications\n\
         \t--offline                 Local only: no cloud sync, no outbound network requests\n\
         \t-V, --version             Print version\n\
         \t-h, --help                Print help",
        env!("CARGO_PKG_VERSION")
    );
}

/// The daemon's entry point, shared by the `onehundod` binary and by `onehundo-desktop` when it is
/// started under the name `onehundod` (the AppImage ships one binary under both names).
pub fn run(args: &[String]) {
    install_signal_handlers();

    let mut cfg = DaemonConfig::default();
    let mut extra_packs: Vec<PathBuf> = Vec::new();
    let mut api_key_arg: Option<String> = None;
    let mut lock_file_arg: Option<PathBuf> = None;
    let mut initial_mode: Option<ProgressionMode> = None;
    let mut health_enabled = true;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "-h" | "--help" => {
                print_help();
                return;
            }
            "-V" | "--version" => {
                print_version();
                return;
            }
            "--socket" if i + 1 < args.len() => {
                i += 1;
                cfg.socket_path = PathBuf::from(&args[i]);
            }
            "--lock-file" if i + 1 < args.len() => {
                i += 1;
                lock_file_arg = Some(PathBuf::from(&args[i]));
            }
            "--config-dir" if i + 1 < args.len() => {
                i += 1;
                cfg.config_dir = PathBuf::from(&args[i]);
            }
            "--data-dir" if i + 1 < args.len() => {
                i += 1;
                // The data dir's packs replace the default data dir's packs (never both), so a
                // daemon pointed at another data dir never loads the user's installed packs and
                // their save watch paths.
                let previous_packs = cfg.data_dir.join("packs");
                cfg.data_dir = PathBuf::from(&args[i]);
                cfg.packs_dirs.retain(|p| p != &previous_packs);
                cfg.packs_dirs.push(cfg.data_dir.join("packs"));
            }
            "--pack" if i + 1 < args.len() => {
                i += 1;
                extra_packs.push(PathBuf::from(&args[i]));
            }
            "--packs-dir" if i + 1 < args.len() => {
                i += 1;
                cfg.packs_dirs.push(PathBuf::from(&args[i]));
            }
            "--watch-dir" if i + 1 < args.len() => {
                i += 1;
                cfg.watched_observation_dirs.push(WatchedObservationDir {
                    path: PathBuf::from(&args[i]),
                    canonical_game_id: None,
                });
            }
            "--watch-interval-ms" if i + 1 < args.len() => {
                i += 1;
                if let Ok(ms) = args[i].parse::<u64>() {
                    cfg.watch_poll_interval_ms = ms;
                }
            }
            "--watch-debounce-ms" if i + 1 < args.len() => {
                i += 1;
                if let Ok(ms) = args[i].parse::<u64>() {
                    cfg.watch_debounce_ms = ms;
                }
            }
            "--retroarch-addr" if i + 1 < args.len() => {
                i += 1;
                if args[i] == "none" {
                    cfg.retroarch_udp_addr = None;
                } else {
                    cfg.retroarch_udp_addr = Some(args[i].clone());
                }
            }
            "--mode" if i + 1 < args.len() => {
                i += 1;
                match ProgressionMode::from_str_strict(args[i].trim()) {
                    Some(m) => initial_mode = Some(m),
                    None => {
                        crate::log_line!(
                            "Invalid --mode '{}' (expected STANDARD, ENCORE, or SPECTATOR)",
                            args[i]
                        );
                        std::process::exit(2);
                    }
                }
            }
            "--health-addr" if i + 1 < args.len() => {
                i += 1;
                if args[i] == "none" {
                    health_enabled = false;
                } else {
                    cfg.health_bind_addr = args[i].clone();
                }
            }
            "--platform-url" if i + 1 < args.len() => {
                i += 1;
                cfg.platform_url = Some(args[i].clone());
            }
            "--api-key" if i + 1 < args.len() => {
                i += 1;
                api_key_arg = Some(args[i].clone());
            }
            "--sync-interval-ms" if i + 1 < args.len() => {
                i += 1;
                if let Ok(ms) = args[i].parse::<u64>() {
                    cfg.sync_interval_ms = ms;
                }
            }
            "--no-notify" => {
                cfg.notifications_enabled = false;
            }
            "--offline" => {
                cfg.offline_mode = true;
            }
            other => {
                crate::log_line!("Unknown argument: {}", other);
                std::process::exit(2);
            }
        }
        i += 1;
    }

    let lock_path = lock_file_arg.unwrap_or_else(|| default_lock_path(&cfg.socket_path));
    let _instance_lock = match InstanceLock::acquire(&lock_path) {
        Ok(lock) => lock,
        Err(LockAcquireError::AlreadyRunning { path, pid }) => {
            let pid_note = pid.map(|p| format!(" (pid {})", p)).unwrap_or_default();
            crate::log_line!(
                "[onehundod] Another onehundod instance is already running{} (lockfile: {}); exiting cleanly.",
                pid_note,
                path.display()
            );
            std::process::exit(0);
        }
        Err(LockAcquireError::Io(err)) => {
            crate::log_line!("[onehundod] Failed to acquire instance lockfile: {}", err);
            std::process::exit(1);
        }
    };

    // Before the engine reads them: a changed key takes the previous account's device and name out.
    if let Some(key) = api_key_arg {
        if let Err(e) = replace_api_key(&cfg.config_dir, &key) {
            crate::log_line!("[onehundod] Failed saving credentials: {}", e);
            std::process::exit(1);
        }
    }

    // Another data dir is left as it is found.
    if cfg.data_dir == default_data_dir() {
        refresh_data_packs(&bundled_packs_dirs(), &cfg.data_dir.join("packs"));
        cfg.remote_pack_updates = true;
    }

    let engine = match DaemonEngine::initialize(cfg) {
        Ok(e) => e,
        Err(err) => {
            crate::log_line!("[onehundod] Failed to initialize daemon: {}", err);
            std::process::exit(1);
        }
    };

    if let Some(mode) = initial_mode {
        let _ = engine.set_progression_mode(None, mode);
        crate::out_line!("[onehundod] Initial progression mode set to {}", mode.as_str());
    }

    for p in extra_packs {
        match engine.load_pack_path(&p) {
            Ok(id) => crate::out_line!("[onehundod] Loaded pack '{}' from {}", id, p.display()),
            Err(e) => crate::log_line!("[onehundod] Failed loading pack '{}': {}", p.display(), e),
        }
    }

    let shutdown = Arc::new(AtomicBool::new(false));
    let signal_flag = Arc::new(AtomicBool::new(false));
    let runtime = match start_daemon_runtime(
        Arc::clone(&engine),
        health_enabled,
        Arc::clone(&shutdown),
        Some(Arc::clone(&signal_flag)),
    ) {
        Ok(r) => r,
        Err(e) => {
            crate::log_line!("[onehundod] Startup error: {}", e);
            std::process::exit(1);
        }
    };

    crate::out_line!(
        "[onehundod] IPC listening on {}",
        engine.config.socket_path.display()
    );
    if engine.config.offline_mode {
        crate::out_line!("[onehundod] Offline mode: cloud sync disabled; no outbound network requests");
    }
    if let Some(addr) = runtime.health_addr {
        crate::out_line!("[onehundod] Game Health UI & API listening on http://{}", addr);
    }

    while !shutdown.load(Ordering::Relaxed) {
        if SIGNAL_STOP.load(Ordering::Relaxed) {
            signal_flag.store(true, Ordering::SeqCst);
            shutdown.store(true, Ordering::SeqCst);
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }

    runtime.shutdown_and_join();
    crate::out_line!("[onehundod] Shutdown complete.");
}
