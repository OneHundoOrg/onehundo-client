mod common;

use onehundo_client::core::config::{DaemonConfig, NotificationSettings};
use onehundo_client::core::engine::DaemonEngine;
use onehundo_client::core::types::{IngestionPlane, ProgressionMode, TrustTier, VerificationState};
use onehundo_client::icons::{cache_icon_from_url, IconPlatform, IconVariant};
use onehundo_client::diagnostics::server::start_health_http_server;
use onehundo_client::evaluation::semantic_events::SemanticEventPayload;
use onehundo_client::packs::matcher::MatchQuery;
use onehundo_client::sync::http::http_request;
use onehundo_client::ui::desktop::backend::DesktopBackend;
use onehundo_client::ui::desktop::tray::{CloseAction, TrayModel, TrayStatus, TrayVisualState};
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[test]
fn instant_game_active_notification_deduplicates_across_sessions_and_process_polls() {
    let dir = common::temp_test_dir("desktop_game_active");
    let packs_dir = dir.join("packs");
    fs::create_dir_all(&packs_dir).unwrap();

    let ls_src =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("packs/nintendo.oot.longshot.pc.onehundo");
    fs::copy(&ls_src, packs_dir.join("nintendo.oot.longshot.pc.onehundo")).unwrap();

    let cfg = DaemonConfig {
        config_dir: dir.join("cfg"),
        data_dir: dir.join("data"),
        socket_path: dir.join("onehundo.sock"),
        packs_dirs: vec![packs_dir],
        notifications_enabled: false,
        ..Default::default()
    };

    let engine = DaemonEngine::initialize(cfg).expect("init engine");

    // Process scanner records last_process_scan_at even when no game is running (isolated: never reads real /proc)
    let _ = engine.evaluate_detected_processes(&[]);
    let initial_snap = engine.health_snapshot().unwrap();
    assert!(initial_snap.last_process_scan_at.is_some());
    assert!(initial_snap.active_trackings.is_empty());

    // 1. Launcher bridge start -> "OneHundo active" dispatched once & active_trackings populated
    engine
        .report_launcher_game(
            "recomp_launcher",
            Some("nintendo.oot.longshot.pc".to_string()),
            None,
            None,
            Some("longshot".to_string()),
            None,
            None,
            None,
            true,
        )
        .expect("report active launcher game");

    let snap = engine.health_snapshot().unwrap();
    assert_eq!(snap.active_trackings.len(), 1);
    assert!(snap.active_trackings[0].source.contains("Launcher"));
    assert_eq!(snap.active_trackings[0].detail, "longshot");

    let active_notifs: Vec<_> = snap
        .recent_notifications
        .iter()
        .filter(|n| n.kind == "game_active")
        .collect();
    assert_eq!(active_notifs.len(), 1);
    assert_eq!(active_notifs[0].title, "OneHundo active");
    assert!(
        active_notifs[0]
            .body
            .starts_with("Tracking The Legend of Zelda: Ocarina of Time"),
        "unexpected body: {}",
        active_notifs[0].body
    );

    // 2. Repeated launcher heartbeat & IPC session for same game while active -> still 1 notification
    engine
        .report_launcher_game(
            "recomp_launcher",
            Some("nintendo.oot.longshot.pc".to_string()),
            None,
            None,
            Some("longshot".to_string()),
            None,
            None,
            None,
            true,
        )
        .expect("repeat launcher heartbeat");
    let (sess1, matched) = engine.start_session(
        "sess-oot-1".to_string(),
        "longshot_ns2".to_string(),
        "nintendo.oot.longshot.pc".to_string(),
        MatchQuery {
            recomp_game_id: Some("longshot".to_string()),
            ..Default::default()
        },
        IngestionPlane::SemanticEvent,
        ProgressionMode::Standard,
        TrustTier::VerifiedIntegration,
    );
    assert!(matched.is_some());

    let snap2 = engine.health_snapshot().unwrap();
    assert_eq!(
        snap2
            .recent_notifications
            .iter()
            .filter(|n| n.kind == "game_active")
            .count(),
        1
    );
    assert!(snap2
        .active_trackings
        .iter()
        .any(|t| t.source == "Live game hook"));
    assert!(
        snap2
            .library_games
            .iter()
            .any(|g| g.canonical_game_id == "nintendo.oot.longshot.pc" && g.active)
    );

    // 3. Ending both launcher active state & session clears active_trackings and re-arms notification
    engine
        .report_launcher_game(
            "recomp_launcher",
            Some("nintendo.oot.longshot.pc".to_string()),
            None,
            None,
            Some("longshot".to_string()),
            None,
            None,
            None,
            false,
        )
        .expect("report launcher inactive");
    engine.end_session(&sess1.session_id);
    assert!(engine.health_snapshot().unwrap().active_trackings.is_empty());

    let _ = engine.start_session(
        "sess-oot-2".to_string(),
        "longshot_ns2".to_string(),
        "nintendo.oot.longshot.pc".to_string(),
        MatchQuery {
            recomp_game_id: Some("longshot".to_string()),
            ..Default::default()
        },
        IngestionPlane::SemanticEvent,
        ProgressionMode::Standard,
        TrustTier::VerifiedIntegration,
    );

    let snap3 = engine.health_snapshot().unwrap();
    assert_eq!(
        snap3
            .recent_notifications
            .iter()
            .filter(|n| n.kind == "game_active")
            .count(),
        2
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn desktop_backend_tray_autostart_auth_and_loopback_http() {
    let dir = common::temp_test_dir("desktop_backend");
    let packs_dir = dir.join("packs");
    fs::create_dir_all(&packs_dir).unwrap();
    let bb_src =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("packs/sony.bloodborne.bbport.onehundo");
    fs::copy(&bb_src, packs_dir.join("sony.bloodborne.bbport.onehundo")).unwrap();

    let cfg = DaemonConfig {
        config_dir: dir.join("cfg"),
        data_dir: dir.join("data"),
        socket_path: dir.join("onehundo.sock"),
        packs_dirs: vec![packs_dir],
        notifications_enabled: false,
        platform_url: Some("https://onehundo.org".to_string()),
        ..Default::default()
    };

    let engine = DaemonEngine::initialize(cfg).expect("init engine");
    let autostart_file = dir.join("autostart/onehundo.desktop");
    let backend = DesktopBackend::from_test_engine(Arc::clone(&engine), autostart_file.clone())
        .expect("create test backend");

    // 1. Initial tray state: SignInNeeded -> signed in (Idle) -> ActiveGame -> Paused -> Quit
    let snap0 = backend.fetch_snapshot().unwrap();
    let mut tray = TrayModel::new(
        snap0.tracking_paused,
        snap0.account_signed_in,
        backend.is_launch_at_login(),
        true,
    );
    assert_eq!(tray.status, TrayStatus::SignInNeeded);
    assert_eq!(tray.visual_state(), TrayVisualState::SignInNeeded);
    assert_eq!(tray.handle_window_close_requested(true), CloseAction::HideToTray);
    assert!(!tray.window_visible);
    tray.handle_open_requested();
    assert!(tray.window_visible);

    // 2. Autostart toggle creates & removes valid desktop file
    assert!(!backend.is_launch_at_login());
    assert!(backend.set_launch_at_login(true).unwrap());
    assert!(backend.is_launch_at_login());
    let desktop_contents = fs::read_to_string(&autostart_file).unwrap();
    assert!(desktop_contents.contains("--minimized"));
    assert!(!backend.set_launch_at_login(false).unwrap());
    assert!(!autostart_file.exists());

    // 3. Account save stores 0600 credentials and never leaks key in snapshots
    let secret = "oh_live_super_secret_desktop_key_12345";
    backend
        .save_account(secret.to_string(), Some("playerone".to_string()))
        .expect("save account");
    let mode = fs::metadata(dir.join("cfg/credentials.json"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600);

    let snap1 = backend.fetch_snapshot().unwrap();
    assert!(snap1.account_signed_in);
    assert_eq!(snap1.account_username.as_deref(), Some("playerone"));
    let snap1_json = serde_json::to_string(&snap1).unwrap();
    assert!(!snap1_json.contains(secret));

    tray.sync_state(
        snap1.tracking_paused,
        snap1.account_signed_in,
        false,
        None,
        None,
        None,
    );
    assert_eq!(tray.status, TrayStatus::TrackingActive);
    assert_eq!(tray.visual_state(), TrayVisualState::Idle);

    tray.sync_state(
        false,
        true,
        false,
        Some("Bloodborne".to_string()),
        Some("Live game hook · bbport session".to_string()),
        None,
    );
    assert_eq!(tray.visual_state(), TrayVisualState::ActiveGame);
    assert!(tray.tooltip_summary().contains("Bloodborne"));
    assert!(tray.tooltip_detail().contains("bbport session"));
    assert!(tray.menu_status_label().contains("Tracking: Bloodborne"));

    tray.sync_state(
        true,
        true,
        false,
        Some("Bloodborne".to_string()),
        Some("Live game hook · bbport session".to_string()),
        None,
    );
    assert_eq!(tray.visual_state(), TrayVisualState::Paused);

    // 4. Pause & resume gating over loopback HTTP + CSRF refusal
    let shutdown = Arc::new(AtomicBool::new(false));
    let (addr, handle) =
        start_health_http_server(Arc::clone(&engine), "127.0.0.1:0", Arc::clone(&shutdown))
            .expect("bind loopback server");
    let base = format!("http://{}", addr);

    // Cross-origin pause must be rejected (403)
    {
        let mut s = TcpStream::connect(addr).unwrap();
        let body = r#"{"paused":true}"#;
        let req = format!(
            "POST /session/pause HTTP/1.1\r\nHost: {}\r\nOrigin: https://evil.example\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            addr,
            body.len(),
            body
        );
        s.write_all(req.as_bytes()).unwrap();
        let mut raw_resp = String::new();
        let _ = s.read_to_string(&mut raw_resp);
        assert!(raw_resp.starts_with("HTTP/1.1 403"), "got: {}", raw_resp);
    }

    // Authorized loopback pause works
    let pause_resp = http_request(
        "POST",
        &format!("{}/session/pause", base),
        None,
        Some(r#"{"paused":true}"#),
        None,
    )
    .unwrap();
    assert_eq!(pause_resp.status, 200);
    assert!(backend.fetch_snapshot().unwrap().tracking_paused);

    // While paused, unlock attempts do not record trophies
    let (sess_paused, _) = engine.start_session(
        "sess-paused".to_string(),
        "bbport".to_string(),
        "sony.bloodborne".to_string(),
        MatchQuery {
            recomp_game_id: Some("bbport".to_string()),
            ..Default::default()
        },
        IngestionPlane::SemanticEvent,
        ProgressionMode::Standard,
        TrustTier::Local,
    );
    let ev1 = SemanticEventPayload {
        event_type: "UNLOCK_REQUEST".to_string(),
        canonical_game_id: "sony.bloodborne".to_string(),
        producer_id: "bbport".to_string(),
        session_id: sess_paused.session_id,
        sequence_number: 1,
        idempotency_key: None,
        timestamp_nanos: None,
        key: "a02".to_string(),
        int_value: None,
        float_value: None,
        string_value: None,
        progression_mode: Some("STANDARD".to_string()),
        trust_tier: Some("LOCAL".to_string()),
        evidence_class: None,
        verification_state: None,
    };
    let blocked = engine.handle_plane_b_event(None, &ev1, "{}").unwrap();
    assert!(blocked.newly_unlocked.is_empty());
    assert_eq!(engine.health_snapshot().unwrap().total_journal_events, 0);

    // Resume via backend and verify unlock succeeds
    assert!(!backend.set_tracking_paused(false).unwrap());
    let mut ev2 = ev1;
    ev2.sequence_number = 2;
    let resumed = engine.handle_plane_b_event(None, &ev2, "{}").unwrap();
    assert_eq!(resumed.newly_unlocked.len(), 1);

    let snap2 = backend.fetch_snapshot().unwrap();
    assert!(snap2.recent_trophies.iter().any(|t| t.achievement_title == "Yharnam Sunrise"));
    assert!(snap2.active_trackings.iter().any(|t| t.game_title.contains("Bloodborne")));

    let auth_status = http_request("GET", &format!("{}/auth/status", base), None, None, None)
        .unwrap();
    assert_eq!(auth_status.status, 200);
    assert!(auth_status.body.contains("\"signed_in\":true"));
    assert!(!auth_status.body.contains(secret));

    backend.sign_out().unwrap();
    assert!(!backend.fetch_snapshot().unwrap().account_signed_in);

    tray.handle_quit_requested();
    assert_eq!(tray.handle_window_close_requested(true), CloseAction::Exit);

    shutdown.store(true, Ordering::SeqCst);
    let _ = handle.join();
    backend.shutdown();
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn notification_settings_default_on_and_are_kept() {
    let dir = common::temp_test_dir("notification_settings");
    let cfg = || DaemonConfig {
        config_dir: dir.join("cfg"),
        data_dir: dir.join("data"),
        socket_path: dir.join("onehundo.sock"),
        packs_dirs: Vec::new(),
        notifications_enabled: false,
        platform_url: None,
        ..Default::default()
    };
    let both = |show_over_fullscreen, unlock_sound| NotificationSettings {
        show_over_fullscreen,
        unlock_sound,
    };
    let engine = DaemonEngine::initialize(cfg()).expect("init engine");
    let snapshot = |e: &DaemonEngine| e.health_snapshot().unwrap().notification_settings;
    assert_eq!(snapshot(&engine), Some(both(true, true)));

    // Over the local API one setting changes without touching the other.
    let shutdown = Arc::new(AtomicBool::new(false));
    let (addr, server) =
        start_health_http_server(Arc::clone(&engine), "127.0.0.1:0", Arc::clone(&shutdown))
            .expect("bind test health server");
    let post = |body: &str| {
        let url = format!("http://{}/notifications/settings", addr);
        http_request("POST", &url, None, Some(body), None).unwrap().status
    };
    assert_eq!(post(r#"{"unlock_sound":false}"#), 200);
    assert_eq!(snapshot(&engine), Some(both(true, false)));
    assert_eq!(post(r#"{"unlock_sound":"loud"}"#), 400);
    assert_eq!(snapshot(&engine), Some(both(true, false)));

    // From the window, which holds the engine.
    let backend = DesktopBackend::from_test_engine(Arc::clone(&engine), dir.join("a.desktop")).unwrap();
    backend.set_notification_settings(both(false, true)).unwrap();
    assert_eq!(snapshot(&engine), Some(both(false, true)));

    // Saving something else keeps them, and so does a restart.
    engine.set_tracking_paused(true);
    shutdown.store(true, Ordering::SeqCst);
    let _ = server.join();
    drop((backend, engine));
    let reopened = DaemonEngine::initialize(cfg()).expect("reopen engine");
    assert_eq!(snapshot(&reopened), Some(both(false, true)));
    reopened.set_notification_settings(both(true, false)).unwrap();
    drop(reopened);
    let reopened = DaemonEngine::initialize(cfg()).expect("reopen engine again");
    assert_eq!(snapshot(&reopened), Some(both(true, false)));

    // A setting that can't be saved isn't applied either.
    fs::remove_dir_all(dir.join("cfg")).unwrap();
    fs::write(dir.join("cfg"), "a file where the config dir was").unwrap();
    assert!(reopened.set_notification_settings(both(false, true)).is_err());
    assert_eq!(snapshot(&reopened), Some(both(true, false)));

    drop(reopened);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn account_name_follows_the_key_it_came_with() {
    let dir = common::temp_test_dir("account_name");
    let cfg = || DaemonConfig {
        config_dir: dir.join("cfg"),
        data_dir: dir.join("data"),
        socket_path: dir.join("onehundo.sock"),
        packs_dirs: Vec::new(),
        notifications_enabled: false,
        platform_url: None,
        ..Default::default()
    };
    let engine = DaemonEngine::initialize(cfg()).expect("init engine");
    let name = |engine: &DaemonEngine| engine.account_status().1;
    let save = |key: &str, user: Option<&str>| {
        engine
            .set_account_credentials(Some(key.to_string()), user.map(str::to_string), false)
            .expect("save account");
    };

    save("oh_live_first", Some("@playerone"));
    assert_eq!(name(&engine).as_deref(), Some("playerone"));

    // The same key again, without a name, is still the same account.
    save("oh_live_first", None);
    assert_eq!(name(&engine).as_deref(), Some("playerone"));

    // Another key without a name may be anyone's: the old name must not stand for it.
    save("oh_live_second", None);
    assert_eq!(name(&engine), None);
    assert!(engine.account_status().0, "still signed in");

    // Signing in again fills the missing name in, and it survives a restart.
    save("oh_live_third", Some("playertwo"));
    assert_eq!(name(&engine).as_deref(), Some("playertwo"));
    drop(engine);
    let reopened = DaemonEngine::initialize(cfg()).expect("reopen engine");
    assert_eq!(name(&reopened).as_deref(), Some("playertwo"));

    drop(reopened);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn source_gated_achievement_icons_are_cached_and_resolved_by_unlock_source() {
    let dir = common::temp_test_dir("source_gated_icons");
    let cfg = DaemonConfig {
        config_dir: dir.join("cfg"),
        data_dir: dir.join("data"),
        socket_path: dir.join("onehundo.sock"),
        packs_dirs: Vec::new(),
        notifications_enabled: false,
        platform_url: None,
        ..Default::default()
    };

    let engine = DaemonEngine::initialize(cfg).expect("init engine");
    let cache_dir = engine.config.icon_cache_dir();

    // Serve valid PNG bytes over a loopback HTTP server so caching downloads real binary bytes.
    let mut png = Vec::new();
    png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    png.extend_from_slice(&13u32.to_be_bytes());
    png.extend_from_slice(b"IHDR");
    png.extend_from_slice(&32u32.to_be_bytes());
    png.extend_from_slice(&32u32.to_be_bytes());
    png.extend_from_slice(&[8, 6, 0, 0, 0]);
    png.extend_from_slice(&[0u8; 4]);

    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let png_srv = png.clone();
    let srv = std::thread::spawn(move || {
        for stream in listener.incoming().take(2) {
            let mut s = stream.unwrap();
            let mut buf = [0u8; 1024];
            let _ = s.read(&mut buf);
            let hdr = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                png_srv.len()
            );
            s.write_all(hdr.as_bytes()).unwrap();
            s.write_all(&png_srv).unwrap();
        }
    });

    let psn_icon = cache_icon_from_url(
        &cache_dir,
        IconPlatform::Psn,
        "sony.bloodborne",
        "0",
        IconVariant::Unlocked,
        &format!("http://{}/bb_0.png", addr),
    )
    .expect("cache Bloodborne PSN icon");
    let steam_icon = cache_icon_from_url(
        &cache_dir,
        IconPlatform::Steam,
        "bandai_namco.dark_souls_3",
        "ACH_01",
        IconVariant::Unlocked,
        &format!("http://{}/ds3_01.png", addr),
    )
    .expect("cache DS3 Steam icon");
    srv.join().unwrap();

    // Engine resolves cached icons ONLY when unlock_source matches.
    assert_eq!(
        engine.resolve_unlock_icon("psn", "sony.bloodborne", "0"),
        Some(psn_icon.clone())
    );
    assert_eq!(
        engine.resolve_unlock_icon("steam", "bandai_namco.dark_souls_3", "ACH_01"),
        Some(steam_icon.clone())
    );
    assert_eq!(engine.resolve_unlock_icon("bbport", "sony.bloodborne", "0"), None);
    assert_eq!(engine.resolve_unlock_icon("onehundo_trusted", "sony.bloodborne", "0"), None);
    assert_eq!(engine.resolve_unlock_icon("steam", "sony.bloodborne", "0"), None);
    assert_eq!(engine.resolve_unlock_icon("psn", "bandai_namco.dark_souls_3", "ACH_01"), None);

    // Matching platform unlocks carry the resolved icon_path; bbport runtime unlock falls back to None.
    engine.notify_platform_unlock(
        "psn",
        "sony.bloodborne",
        Some("Bloodborne"),
        "0",
        "Bloodborne",
        "All trophies acquired",
        0,
        ProgressionMode::Standard,
        TrustTier::Local,
        VerificationState::Verified,
    );
    engine.notify_platform_unlock(
        "steam",
        "bandai_namco.dark_souls_3",
        Some("Dark Souls III"),
        "ACH_01",
        "Enkindle",
        "Light a bonfire flame for the first time.",
        0,
        ProgressionMode::Standard,
        TrustTier::Local,
        VerificationState::Verified,
    );

    let (sess_bb, _) = engine.start_session(
        "sess-bb-icon".to_string(),
        "bbport".to_string(),
        "sony.bloodborne".to_string(),
        MatchQuery::default(),
        IngestionPlane::SemanticEvent,
        ProgressionMode::Standard,
        TrustTier::Local,
    );
    let pb = SemanticEventPayload {
        event_type: "UNLOCK_REQUEST".to_string(),
        canonical_game_id: "sony.bloodborne".to_string(),
        producer_id: "bbport".to_string(),
        session_id: sess_bb.session_id,
        sequence_number: 1,
        idempotency_key: None,
        timestamp_nanos: None,
        key: "0".to_string(),
        int_value: None,
        float_value: None,
        string_value: None,
        progression_mode: Some("STANDARD".to_string()),
        trust_tier: Some("LOCAL".to_string()),
        evidence_class: None,
        verification_state: None,
    };
    let out = engine.handle_plane_b_event(None, &pb, "{}").unwrap();
    assert_eq!(out.newly_unlocked.len(), 1);

    let recent = engine.health_snapshot().unwrap().recent_notifications;
    assert_eq!(recent.len(), 3);
    assert_eq!(recent[0].icon_path.as_deref(), psn_icon.to_str());
    assert_eq!(recent[1].icon_path.as_deref(), steam_icon.to_str());
    assert_eq!(recent[2].icon_path, None);

    let _ = fs::remove_dir_all(&dir);
}
