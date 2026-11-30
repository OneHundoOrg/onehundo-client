// Regression tests for the local attack surface of `onehundod`:
// - the Game Health / control HTTP API on 127.0.0.1 refuses cross-origin and DNS-rebinding requests,
// - the IPC Unix socket is owner-only (0600) regardless of umask,
// - credentials (API key, device token) are written 0600 from the start and atomically.

mod common;

use onehundo_client::core::config::{
    load_credentials, load_or_init_config, save_config, save_credentials, write_secret_file,
    Credentials, DaemonConfig,
};
use onehundo_client::core::engine::DaemonEngine;
use onehundo_client::core::lockfile::InstanceLock;
use onehundo_client::diagnostics::server::{local_request_allowed, start_health_http_server};
use onehundo_client::ipc::unix_socket::start_unix_ipc_server;
use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "onehundo-sec-{}-{}-{}",
        label,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn engine_in(dir: &Path) -> Arc<DaemonEngine> {
    let cfg = DaemonConfig {
        config_dir: dir.join("cfg"),
        data_dir: dir.join("data"),
        packs_dirs: vec![],
        notifications_enabled: false,
        ..Default::default()
    };
    DaemonEngine::initialize(cfg).expect("init daemon")
}

fn raw_request(addr: SocketAddr, request: &str) -> String {
    let mut s = TcpStream::connect(addr).expect("connect");
    s.write_all(request.as_bytes()).unwrap();
    let mut resp = String::new();
    let _ = s.read_to_string(&mut resp);
    resp
}

const BOUND: &str = "127.0.0.1:19850";

fn head(lines: &[&str]) -> String {
    let mut h = String::from("POST /shutdown HTTP/1.1\r\n");
    for l in lines {
        h.push_str(l);
        h.push_str("\r\n");
    }
    h
}

#[test]
fn local_request_guard_accepts_cli_and_same_origin_ui() {
    let bound: SocketAddr = BOUND.parse().unwrap();
    for ok in [
        head(&["Host: 127.0.0.1:19850"]),
        head(&["Host: localhost"]),
        head(&["host: LOCALHOST:19850"]),
        head(&["Host: [::1]:19850"]),
        head(&["Host: 127.0.0.1:19850", "Origin: http://127.0.0.1:19850"]),
        head(&["Host: localhost:19850", "Origin: http://localhost:19850", "Sec-Fetch-Site: same-origin"]),
    ] {
        assert_eq!(local_request_allowed(&ok, bound), Ok(()), "{ok:?}");
    }
}

#[test]
fn local_request_guard_refuses_cross_origin_and_rebinding() {
    let bound: SocketAddr = BOUND.parse().unwrap();
    for bad in [
        // DNS rebinding: an attacker hostname that now resolves to 127.0.0.1.
        head(&["Host: evil.example:19850"]),
        head(&["Host: 127.0.0.1.evil.example"]),
        // No Host at all.
        head(&[]),
        // Cross-origin browser POSTs (no-cors "simple" requests still carry Origin).
        head(&["Host: 127.0.0.1:19850", "Origin: https://evil.example"]),
        head(&["Host: 127.0.0.1:19850", "Origin: null"]),
        // Another local web server (e.g. a dev server on :3000) is another origin.
        head(&["Host: 127.0.0.1:19850", "Origin: http://localhost:3000"]),
        head(&["Host: 127.0.0.1:19850", "Origin: https://127.0.0.1:19850"]),
        head(&["Host: 127.0.0.1:19850", "Sec-Fetch-Site: cross-site"]),
    ] {
        assert!(local_request_allowed(&bad, bound).is_err(), "should refuse {bad:?}");
    }
    // Bound to a wildcard address, a LAN IP in Host is still not trusted.
    let wildcard: SocketAddr = "0.0.0.0:19850".parse().unwrap();
    assert!(local_request_allowed(&head(&["Host: 192.168.1.20:19850"]), wildcard).is_err());
    // Bound to a specific IP, that IP is accepted.
    let lan: SocketAddr = "192.168.1.20:19850".parse().unwrap();
    assert_eq!(local_request_allowed(&head(&["Host: 192.168.1.20:19850"]), lan), Ok(()));
}

#[test]
fn health_server_refuses_cross_origin_shutdown_and_rebinding_reads() {
    let dir = temp_dir("http");
    let engine = engine_in(&dir);
    let shutdown = Arc::new(AtomicBool::new(false));
    let (addr, handle) =
        start_health_http_server(Arc::clone(&engine), "127.0.0.1:0", Arc::clone(&shutdown))
            .expect("start health http");

    // A malicious page's blind POST: refused, and the daemon keeps running.
    let csrf = raw_request(
        addr,
        "POST /shutdown HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\nContent-Type: text/plain\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    );
    assert!(csrf.starts_with("HTTP/1.1 403"), "{csrf}");
    assert!(!shutdown.load(Ordering::SeqCst), "cross-origin POST must not stop the daemon");

    let import = raw_request(
        addr,
        "POST /v1/observation/import HTTP/1.1\r\nHost: localhost\r\nOrigin: https://evil.example\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    );
    assert!(import.starts_with("HTTP/1.1 403"), "{import}");

    // A DNS-rebinding page reading local progression: refused by Host.
    let rebound = raw_request(
        addr,
        "GET /progression HTTP/1.1\r\nHost: attacker.example\r\nConnection: close\r\n\r\n",
    );
    assert!(rebound.starts_with("HTTP/1.1 403"), "{rebound}");

    // The CLI and the UI itself still work, with hardening headers.
    let ok = raw_request(addr, "GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    assert!(ok.starts_with("HTTP/1.1 200"), "{ok}");
    assert!(ok.contains("X-Frame-Options: DENY"));
    assert!(ok.contains("X-Content-Type-Options: nosniff"));
    let same_origin = format!(
        "POST /session/mode HTTP/1.1\r\nHost: 127.0.0.1:{p}\r\nOrigin: http://127.0.0.1:{p}\r\nContent-Type: application/json\r\nContent-Length: 19\r\nConnection: close\r\n\r\n{{\"mode\":\"STANDARD\"}}",
        p = addr.port()
    );
    let mode = raw_request(addr, &same_origin);
    assert!(mode.starts_with("HTTP/1.1 200"), "{mode}");

    let stop = raw_request(addr, "POST /shutdown HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
    assert!(stop.starts_with("HTTP/1.1 200"), "{stop}");
    let _ = handle.join();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn ipc_socket_is_owner_only_even_with_a_permissive_umask() {
    let dir = temp_dir("sock");
    let engine = engine_in(&dir);
    let sock = dir.join("onehundo.sock");
    // A permissive umask would otherwise leave the socket group/world-connectable.
    let old = unsafe { libc_umask(0o000) };
    let shutdown = Arc::new(AtomicBool::new(false));
    let started = start_unix_ipc_server(Arc::clone(&engine), &sock, Arc::clone(&shutdown));
    unsafe { libc_umask(old) };
    let handle = started.expect("start ipc");
    let mode = fs::metadata(&sock).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "socket mode was {mode:o}");
    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
    let _ = fs::remove_dir_all(&dir);
}

extern "C" {
    #[link_name = "umask"]
    fn libc_umask(mask: u32) -> u32;
}

#[test]
fn credentials_are_written_0600_and_replace_a_world_readable_file() {
    let dir = temp_dir("creds");
    let path = dir.join("credentials.json");
    fs::write(&path, "{}").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

    let creds = Credentials {
        api_key: Some("oh_live_test_secret".into()),
        device_id: None,
        device_token: Some("ohd_test_token".into()),
    };
    save_credentials(&dir, &creds).expect("save");
    let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "credentials mode was {mode:o}");
    let loaded = load_credentials(&dir);
    assert_eq!(loaded.api_key.as_deref(), Some("oh_live_test_secret"));
    assert_eq!(loaded.device_token.as_deref(), Some("ohd_test_token"));
    let leftovers: Vec<_> = fs::read_dir(&dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "no temp file left behind");

    let other = dir.join("token");
    write_secret_file(&other, b"secret").unwrap();
    assert_eq!(fs::metadata(&other).unwrap().permissions().mode() & 0o777, 0o600);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn set_api_key_never_leaves_the_previous_accounts_device_token() {
    let dir = common::temp_test_dir("set_api_key");
    let cfg_dir = dir.join("home/.config/onehundo");
    let runtime_dir = dir.join("run");
    fs::create_dir_all(&runtime_dir).unwrap();
    let first = Credentials {
        api_key: Some("oh_live_first".to_string()),
        device_id: Some("device-1".to_string()),
        device_token: Some("token-1".to_string()),
    };
    let mut cfg = load_or_init_config(&cfg_dir).unwrap();
    cfg.account_username = Some("playerone".to_string());
    save_config(&cfg_dir, &cfg).unwrap();
    save_credentials(&cfg_dir, &first).unwrap();

    let set_key = |key: &str| {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_onehundo-desktop"));
        common::isolated_daemon_env(&mut cmd, &dir)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env_remove("ONEHUNDO_SOCKET")
            .env_remove("ONEHUNDO_LOCK_FILE")
            .env_remove("ONEHUNDO_CONFIG_DIR")
            .env_remove("ONEHUNDO_API_KEY")
            .args(["set-api-key", key])
            .output()
            .expect("run set-api-key")
    };
    let token = || load_credentials(&cfg_dir).device_token;
    let name = || load_or_init_config(&cfg_dir).unwrap().account_username;

    // A running daemon would go on with its own copy: refused, nothing changed.
    let lock = InstanceLock::acquire(&runtime_dir.join("onehundod.lock")).expect("hold the instance lock");
    let out = set_key("oh_live_second");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("OneHundo is running"));
    assert_eq!(load_credentials(&cfg_dir).api_key.as_deref(), Some("oh_live_first"));
    assert_eq!(token().as_deref(), Some("token-1"));
    assert_eq!(name().as_deref(), Some("playerone"));
    drop(lock);

    // The same key is the same account: its device and name stay.
    assert!(set_key("oh_live_first").status.success());
    assert_eq!(token().as_deref(), Some("token-1"));
    assert_eq!(name().as_deref(), Some("playerone"));

    // Another key takes neither the old device token nor the old name with it.
    let out = set_key("oh_live_second");
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("oh_live_second"));
    let creds = load_credentials(&cfg_dir);
    assert_eq!(creds.active_bearer(), Some("oh_live_second"));
    assert_eq!((creds.device_id, creds.device_token), (None, None));
    assert_eq!(name(), None);
    let mode = fs::metadata(cfg_dir.join("credentials.json")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn daemon_api_key_option_never_leaves_the_previous_accounts_device_token() {
    let dir = common::temp_test_dir("daemon_api_key");
    let cfg_dir = dir.join("cfg");
    let runtime_dir = dir.join("run");
    fs::create_dir_all(&runtime_dir).unwrap();
    let mut cfg = load_or_init_config(&cfg_dir).unwrap();
    cfg.account_username = Some("playerone".to_string());
    save_config(&cfg_dir, &cfg).unwrap();
    let first = Credentials {
        api_key: Some("oh_live_first".to_string()),
        device_id: Some("device-1".to_string()),
        device_token: Some("token-1".to_string()),
    };
    save_credentials(&cfg_dir, &first).unwrap();

    // Runs the daemon until it is up (its socket exists), so it has read what it was given.
    let run_with_key = |key: &str| {
        let socket = runtime_dir.join("onehundo.sock");
        let _ = fs::remove_file(&socket);
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_onehundod"));
        common::isolated_daemon_env(&mut cmd, &dir)
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env_remove("ONEHUNDO_SOCKET")
            .env_remove("ONEHUNDO_LOCK_FILE")
            .env_remove("ONEHUNDO_API_KEY")
            .arg("--config-dir")
            .arg(&cfg_dir)
            .arg("--data-dir")
            .arg(dir.join("data"))
            .args(["--health-addr", "none", "--retroarch-addr", "none", "--no-notify"])
            .args(["--api-key", key])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        let _daemon = common::DaemonGuard::new(cmd.spawn().expect("spawn onehundod"));
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !socket.exists() {
            assert!(std::time::Instant::now() < deadline, "daemon never came up");
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
        let creds = load_credentials(&cfg_dir);
        (creds, load_or_init_config(&cfg_dir).unwrap().account_username)
    };

    // The same key is the same account.
    let (creds, name) = run_with_key("oh_live_first");
    assert_eq!(creds.active_bearer(), Some("token-1"));
    assert_eq!(name.as_deref(), Some("playerone"));

    let (creds, name) = run_with_key("oh_live_second");
    assert_eq!(creds.active_bearer(), Some("oh_live_second"));
    assert_eq!((creds.device_id, creds.device_token), (None, None));
    assert_eq!(name, None);

    let _ = fs::remove_dir_all(&dir);
}
