//! Pack updates from the platform's public index (protocol decision 0006), against a mock platform.

mod common;

use onehundo_client::core::config::DaemonConfig;
use onehundo_client::core::engine::DaemonEngine;
use onehundo_client::core::runner::start_daemon_runtime;
use onehundo_client::evaluation::semantic_events::SemanticEventPayload;
use onehundo_client::core::types::sha256_hex;
use onehundo_client::packs::signature::PackVerificationStatus;
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;

type Routes = Arc<Mutex<HashMap<String, Vec<u8>>>>;
type Hits = Arc<Mutex<HashMap<String, usize>>>;

/// Serves `routes` (200, or 404 for any other path) and counts requests per path.
fn mock_platform(routes: Routes, hits: Hits) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 4096];
            while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            let head = String::from_utf8_lossy(&buf).to_string();
            let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
            *hits.lock().unwrap().entry(path.clone()).or_insert(0) += 1;
            let body = routes.lock().unwrap().get(&path).cloned();
            let (status, body) = match body {
                Some(b) => ("200 OK", b),
                None => ("404 Not Found", b"{}".to_vec()),
            };
            let _ = write!(stream, "HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", status, body.len());
            let _ = stream.write_all(&body);
        }
    });
    format!("http://{}", addr)
}

fn shipped(file: &str) -> Vec<u8> {
    fs::read(Path::new(env!("CARGO_MANIFEST_DIR")).join("packs").join(file)).unwrap()
}

fn entry(base: &str, pack_id: &str, version: &str, path: &str, bytes: &[u8]) -> serde_json::Value {
    json!({
        "canonical_game_id": "x.y", "pack_id": pack_id, "pack_version": version,
        "download_url": format!("{}{}", base, path), "pack_sha256": sha256_hex(bytes)
    })
}

fn engine(dir: &Path, base: Option<&str>, updates: bool, offline: bool) -> Arc<DaemonEngine> {
    let packs: PathBuf = dir.join("data").join("packs");
    fs::create_dir_all(&packs).unwrap();
    DaemonEngine::initialize(DaemonConfig {
        config_dir: dir.join("cfg"),
        data_dir: dir.join("data"),
        socket_path: dir.join("onehundo.sock"),
        packs_dirs: vec![packs],
        platform_url: base.map(str::to_string),
        notifications_enabled: false,
        remote_pack_updates: updates,
        offline_mode: offline,
        watch_home_override: Some(dir.join("home")),
        ..Default::default()
    })
    .expect("init engine")
}

#[test]
fn installs_only_trusted_matching_archives_reloads_and_never_refetches_refused_ones() {
    let dir = common::temp_test_dir("remote_packs");
    let routes: Routes = Arc::default();
    let hits: Hits = Arc::default();
    let base = mock_platform(Arc::clone(&routes), Arc::clone(&hits));

    let longshot = shipped("nintendo.oot.longshot.pc.onehundo");
    let unsigned = shipped("nintendo.majoras_mask.recomp.onehundo");
    let bbport = shipped("sony.bloodborne.bbport.onehundo");
    {
        let mut r = routes.lock().unwrap();
        r.insert("/packs/longshot.onehundo".into(), longshot.clone());
        r.insert("/packs/unsigned.onehundo".into(), unsigned.clone());
        r.insert("/packs/bbport.onehundo".into(), bbport.clone());
        let index = json!({ "packs": [
            entry(&base, "nintendo.oot.longshot.pc", "0.4.1", "/packs/longshot.onehundo", &longshot),
            // Unsigned: refused under the trusted-only rule.
            entry(&base, "nintendo.mm.recomp", "0.2.0", "/packs/unsigned.onehundo", &unsigned),
            // The archive is bbport 0.8.0, not the 9.9.9 the index names.
            entry(&base, "sony.bloodborne.bbport.pc", "9.9.9", "/packs/bbport.onehundo", &bbport),
            // Another host: refused without a request.
            entry("https://evil.example", "nintendo.sm64.recomp", "1.0.0", "/sm64.onehundo", b"x"),
        ]});
        r.insert("/v1/packs/index".into(), serde_json::to_vec(&index).unwrap());
    }

    let eng = engine(&dir, Some(&base), true, false);
    assert!(eng.packs.lock().unwrap().get("nintendo.oot.longshot.pc").is_none());

    let summary = eng.update_packs_from_platform().expect("pack update");
    assert_eq!(summary.installed, vec!["nintendo.oot.longshot.pc 0.4.1".to_string()]);
    let refused: HashMap<_, _> = summary.refused.iter().cloned().collect();
    assert!(refused["nintendo.mm.recomp"].contains("not signed with a trusted key"), "{:?}", refused);
    assert!(refused["sony.bloodborne.bbport.pc"].contains("another pack or version"), "{:?}", refused);
    assert!(refused["nintendo.sm64.recomp"].contains("not allowed"), "{:?}", refused);

    // Written to the data dir and live in the running registry, without a restart.
    let data_packs = dir.join("data").join("packs");
    assert_eq!(fs::read(data_packs.join("nintendo.oot.longshot.pc.onehundo")).unwrap(), longshot);
    assert!(!data_packs.join("nintendo.mm.recomp.onehundo").exists());
    assert!(!data_packs.join("sony.bloodborne.bbport.pc.onehundo").exists());
    {
        let packs = eng.packs.lock().unwrap();
        let held = packs.get("nintendo.oot.longshot.pc").expect("reloaded");
        assert_eq!(held.verification.status, PackVerificationStatus::VerifiedTrustedKey);
        assert!(packs.get("nintendo.mm.recomp").is_none());
    }

    // Again: the index is read, but nothing held or refused is fetched a second time.
    let again = eng.update_packs_from_platform().expect("second pack update");
    assert!(again.installed.is_empty() && again.refused.is_empty(), "{:?}", again);
    let h = hits.lock().unwrap();
    assert_eq!(h["/v1/packs/index"], 2);
    for path in ["/packs/longshot.onehundo", "/packs/unsigned.onehundo", "/packs/bbport.onehundo"] {
        assert_eq!(h[path], 1, "{}", path);
    }
    drop(h);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn makes_no_request_offline_or_for_another_data_dir() {
    let dir = common::temp_test_dir("remote_packs_off");
    let routes: Routes = Arc::default();
    let hits: Hits = Arc::default();
    let base = mock_platform(Arc::clone(&routes), Arc::clone(&hits));

    let offline = engine(&dir.join("a"), Some(&base), true, true);
    assert!(offline.update_packs_from_platform().is_err());
    let not_default = engine(&dir.join("b"), Some(&base), false, false);
    assert!(not_default.update_packs_from_platform().is_err());
    assert!(hits.lock().unwrap().is_empty(), "no request may be made");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn offline_daemon_with_credentials_and_a_platform_makes_no_request_at_all() {
    // The whole runtime (sync worker, pack updates, IPC, watchers) with a platform URL, a stored
    // API key and an unsynced event: `--offline` must still send nothing (AGENTS.md §5 Client).
    let dir = common::temp_test_dir("offline_runtime");
    let routes: Routes = Arc::default();
    let hits: Hits = Arc::default();
    let base = mock_platform(Arc::clone(&routes), Arc::clone(&hits));
    let eng = engine(&dir, Some(&base), true, true);
    eng.set_account_credentials(Some("oh_live_offline_runtime_key".to_string()), None, false)
        .expect("store key locally");
    let ev = SemanticEventPayload {
        event_type: "UNLOCK_REQUEST".into(),
        canonical_game_id: "test.offline".into(),
        producer_id: "offline_test".into(),
        session_id: "20000000-0000-4000-8000-000000000001".into(),
        sequence_number: 1,
        idempotency_key: None,
        timestamp_nanos: None,
        key: "ach_offline".into(),
        int_value: Some(1),
        float_value: None,
        string_value: None,
        progression_mode: None,
        trust_tier: None,
        evidence_class: None,
        verification_state: None,
    };
    eng.handle_plane_b_event(None, &ev, "{}").expect("journal locally");

    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let runtime = start_daemon_runtime(Arc::clone(&eng), false, Arc::clone(&shutdown), None)
        .expect("start runtime");
    assert!(eng.sync_now().is_err());
    assert!(eng.ensure_device_registered().is_err());
    assert!(eng.update_packs_from_platform().is_err());
    assert!(eng.sync_if_pending().expect("no error").is_none());
    thread::sleep(std::time::Duration::from_millis(1500));
    runtime.shutdown_and_join();

    assert!(hits.lock().unwrap().is_empty(), "offline sent {:?}", hits.lock().unwrap());
    let _ = fs::remove_dir_all(&dir);
}
