//! SELF_REPORTED → TRUSTED upgrades (platform decision 0061): the first TRUSTED unlock of an
//! achievement held only as SELF_REPORTED is celebrated like a first unlock and dated by itself,
//! whether the daemon sees it live or the platform reports `upgraded_to_trusted` on sync. A
//! SELF_REPORTED unlock after a TRUSTED one changes nothing shown and is never celebrated.

mod common;

use ed25519_dalek::{Signer, SigningKey};
use onehundo_client::core::config::DaemonConfig;
use onehundo_client::core::engine::DaemonEngine;
use onehundo_client::core::trust::TrustClassification;
use onehundo_client::core::types::{IngestionPlane, ProgressionMode, TrustTier};
use onehundo_client::evaluation::semantic_events::SemanticEventPayload;
use onehundo_client::packs::matcher::MatchQuery;
use onehundo_client::packs::signature::pack_signing_message;
use onehundo_client::storage::state::{list_trophies, TrophyRecord};
use onehundo_client::sync::client::SyncEventResult;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const SEED: [u8; 32] = [21u8; 32];
const KEY_ID: &str = "upgrade-test-publisher";
const PRODUCER: &str = "upgrade_test_port";
const GAME: &str = "test.upgrade";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn manifest(pack_id: &str, build_id: &str) -> Value {
    json!({
        "manifest_version": "0.1.0",
        "pack_id": pack_id,
        "pack_version": "1.0.0",
        "canonical_game_id": GAME,
        "title": "Upgrade Test",
        "matchers": [{"matcher_type": "build_id", "value": build_id}],
        "profiles": {"semantic": {"enabled": true, "producer_ids": [PRODUCER]}},
        "achievements": [
            {"canonical_achievement_id": "ach_one", "title": "One", "description": "First.", "points": 10,
             "supported_modes": ["STANDARD"], "minimum_trust_tier": "LOCAL"},
            {"canonical_achievement_id": "ach_two", "title": "Two", "description": "Second.", "points": 10,
             "supported_modes": ["STANDARD"], "minimum_trust_tier": "LOCAL"}
        ]
    })
}

/// Engine with the same game in a pack signed by a trusted key and in an unsigned pack.
fn engine(dir: &Path, platform_url: Option<String>) -> Arc<DaemonEngine> {
    let cfg_dir = dir.join("cfg");
    let packs_dir = dir.join("packs");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(&packs_dir).unwrap();
    let key = SigningKey::from_bytes(&SEED);
    let pk = hex(key.verifying_key().as_bytes());
    fs::write(
        cfg_dir.join("trusted-keys.json"),
        json!({"keyring_version": "0.1.0", "keys": [{"key_id": KEY_ID, "public_key": pk, "publisher": "Upgrade Test"}]}).to_string(),
    )
    .unwrap();
    let mut signed = manifest("test.upgrade.signed", "trusted-build");
    signed["signature"] = json!({
        "alg": "ed25519", "key_id": KEY_ID, "signer_public_key": pk,
        "canonicalization": "rfc8785-jcs", "signed_at": "2026-12-01T00:00:00Z"
    });
    let message = pack_signing_message(&signed, &BTreeMap::new()).unwrap();
    signed["signature"]["sig"] = json!(hex(&key.sign(&message).to_bytes()));
    let signed = serde_json::to_vec(&signed).unwrap();
    fs::write(packs_dir.join("signed.onehundo"), common::build_test_zip(&[("manifest.json", &signed, 0o100644 << 16)])).unwrap();
    let unsigned = serde_json::to_vec(&manifest("test.upgrade.unsigned", "unsigned-build")).unwrap();
    fs::write(packs_dir.join("unsigned.onehundo"), common::build_test_zip(&[("manifest.json", &unsigned, 0o100644 << 16)])).unwrap();
    if platform_url.is_some() {
        fs::write(cfg_dir.join("credentials.json"), json!({"api_key": "oh_live_upgrade_test"}).to_string()).unwrap();
    }

    let cfg = DaemonConfig {
        config_dir: cfg_dir,
        data_dir: dir.join("data"),
        packs_dirs: vec![packs_dir],
        notifications_enabled: false,
        watch_home_override: Some(dir.join("home")),
        platform_url,
        ..Default::default()
    };
    DaemonEngine::initialize(cfg).expect("init engine")
}

fn start(engine: &DaemonEngine, sid: &str, build: &str) {
    let (_, matched) = engine.start_session(
        sid.to_string(),
        PRODUCER.to_string(),
        GAME.to_string(),
        MatchQuery { build_id: Some(build.to_string()), ..Default::default() },
        IngestionPlane::SemanticEvent,
        ProgressionMode::Standard,
        TrustTier::VerifiedIntegration,
    );
    assert!(matched.is_some(), "{} must match a pack", build);
}

fn unlock(engine: &DaemonEngine, sid: &str, seq: i64, key: &str) -> Vec<(String, bool, bool)> {
    let ev = SemanticEventPayload {
        event_type: "UNLOCK_REQUEST".into(),
        canonical_game_id: GAME.into(),
        producer_id: PRODUCER.into(),
        session_id: sid.into(),
        sequence_number: seq,
        idempotency_key: None,
        timestamp_nanos: None,
        key: key.into(),
        int_value: Some(1),
        float_value: None,
        string_value: None,
        progression_mode: None,
        trust_tier: None,
        evidence_class: None,
        verification_state: None,
    };
    let out = engine.handle_plane_b_event(None, &ev, "{}").expect("plane B event commits");
    out.newly_unlocked.into_iter().map(|u| (u.canonical_achievement_id, u.first_time, u.upgraded_to_trusted)).collect()
}

fn unlock_notifications(engine: &DaemonEngine) -> usize {
    engine.notifications.recent().iter().filter(|n| n.kind == "achievement_unlock").count()
}

fn trophy(engine: &DaemonEngine, key: &str) -> TrophyRecord {
    let db = engine.db.lock().unwrap();
    list_trophies(&db, Some(GAME)).unwrap().into_iter().find(|t| t.canonical_achievement_id == key).expect("trophy recorded")
}

/// Timestamps have one-second precision: wait so the next unlock is strictly later.
fn next_second() {
    thread::sleep(Duration::from_millis(1100));
}

#[test]
fn self_reported_then_trusted_is_celebrated_and_dated_by_the_trusted_unlock() {
    let dir = common::temp_test_dir("upgrade_sr_then_trusted");
    let engine = engine(&dir, None);
    let sr = "cccccccc-0000-4000-8000-000000000001";
    let tr = "cccccccc-0000-4000-8000-000000000002";
    start(&engine, sr, "unsigned-build");
    start(&engine, tr, "trusted-build");

    assert_eq!(unlock(&engine, sr, 1, "ach_one"), vec![("ach_one".to_string(), true, false)]);
    let first = trophy(&engine, "ach_one");
    assert_eq!(first.trusted_unlocked_at, None, "an unsigned pack's unlock is self-reported");
    next_second();
    unlock(&engine, sr, 2, "ach_two");
    assert_eq!(unlock_notifications(&engine), 2);
    next_second();

    // The first TRUSTED unlock of a self-reported achievement: notified like a first unlock.
    assert_eq!(unlock(&engine, tr, 1, "ach_one"), vec![("ach_one".to_string(), false, true)]);
    assert_eq!(unlock_notifications(&engine), 3);
    let upgraded = trophy(&engine, "ach_one");
    let trusted_at = upgraded.trusted_unlocked_at.clone().expect("the TRUSTED time is kept");
    assert!(trusted_at > first.first_unlocked_at, "dated by the TRUSTED unlock, never the earlier one");
    assert_eq!(upgraded.first_unlocked_at, first.first_unlocked_at, "the first unlock of any kind never moves");
    assert_eq!(upgraded.last_unlocked_at, trusted_at);
    assert_eq!(upgraded.verification_state, "VERIFIED");

    // The desktop's Recent unlocks lists it first, with the TRUSTED date.
    let recent = engine.health_snapshot().unwrap().recent_trophies;
    assert_eq!(recent[0].canonical_achievement_id, "ach_one");
    assert_eq!(recent[0].unlocked_at.as_deref(), Some(trusted_at.as_str()));

    // A second TRUSTED unlock is no new upgrade.
    next_second();
    assert!(unlock(&engine, tr, 2, "ach_one").is_empty());
    assert_eq!(unlock_notifications(&engine), 3);
    assert_eq!(trophy(&engine, "ach_one").trusted_unlocked_at.as_deref(), Some(trusted_at.as_str()));
}

#[test]
fn trusted_then_self_reported_changes_nothing_shown() {
    let dir = common::temp_test_dir("upgrade_trusted_then_sr");
    let engine = engine(&dir, None);
    let tr = "dddddddd-0000-4000-8000-000000000001";
    let sr = "dddddddd-0000-4000-8000-000000000002";
    start(&engine, tr, "trusted-build");
    start(&engine, sr, "unsigned-build");

    assert_eq!(unlock(&engine, tr, 1, "ach_one"), vec![("ach_one".to_string(), true, false)]);
    let first = trophy(&engine, "ach_one");
    assert_eq!(first.trusted_unlocked_at.as_deref(), Some(first.first_unlocked_at.as_str()));
    next_second();
    // Two later self-reported unlocks: journaled, never celebrated, the TRUSTED date stays.
    assert!(unlock(&engine, sr, 1, "ach_one").is_empty());
    assert!(unlock(&engine, sr, 2, "ach_one").is_empty());
    assert_eq!(unlock_notifications(&engine), 1);
    let after = trophy(&engine, "ach_one");
    assert_eq!(after.trusted_unlocked_at, first.trusted_unlocked_at);
    assert_eq!(after.last_unlocked_at, first.last_unlocked_at);
    let db = engine.db.lock().unwrap();
    let journaled: i64 = db
        .query_row("SELECT COUNT(*) FROM event_journal WHERE key = 'ach_one'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(journaled, 3, "every observation stays in the journal");
}

#[test]
fn sync_result_reads_the_upgrade_flags_and_defaults_them_off() {
    let new: SyncEventResult = serde_json::from_value(json!({
        "idempotency_key": "k", "receipt_status": "RECEIVED", "acceptance_status": "ACCEPTED",
        "verification_state": "VERIFIED", "trust_classification": "TRUSTED", "upgraded_to_trusted": true
    }))
    .unwrap();
    assert!(new.upgraded_to_trusted);
    assert!(!new.newly_unlocked);
    assert_eq!(new.trust_classification, Some(TrustClassification::Trusted));
    let old: SyncEventResult = serde_json::from_value(json!({
        "idempotency_key": "k", "receipt_status": "RECEIVED", "acceptance_status": "ACCEPTED", "verification_state": "VERIFIED"
    }))
    .unwrap();
    assert!(!old.upgraded_to_trusted && !old.newly_unlocked);
}

/// A mock platform that answers every `ach_one` event with `upgraded_to_trusted`.
fn mock_platform() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { break };
            let mut buf = Vec::new();
            let mut chunk = [0u8; 8192];
            let (head, body) = loop {
                let n = stream.read(&mut chunk).unwrap_or(0);
                if n == 0 {
                    break (String::from_utf8_lossy(&buf).to_string(), String::new());
                }
                buf.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&buf).to_string();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let len: usize = head
                        .lines()
                        .find_map(|l| l.split_once(':').filter(|(k, _)| k.eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse().ok()))
                        .unwrap_or(0);
                    if body.len() >= len {
                        break (head.to_string(), body.to_string());
                    }
                }
            };
            let path = head.split_whitespace().nth(1).unwrap_or("").to_string();
            let (status, resp) = if path == "/v1/devices/register" {
                ("201 Created", json!({"device_id": "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee", "device_token": "dev_tok_upgrade_test", "registered_at": "2026-12-02T00:00:00Z"}))
            } else if path == "/v1/sync/events" {
                let v: Value = serde_json::from_str(&body).unwrap();
                let results: Vec<Value> = v["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|ev| {
                        json!({
                            "idempotency_key": ev["idempotency_key"], "receipt_status": "RECEIVED",
                            "acceptance_status": "ACCEPTED", "verification_state": "VERIFIED",
                            "trust_classification": "TRUSTED", "upgraded_to_trusted": ev["key"] == "ach_one"
                        })
                    })
                    .collect();
                ("200 OK", json!({"client_batch_id": v["client_batch_id"], "batch_receipt_status": "RECEIVED", "results": results}))
            } else {
                ("404 Not Found", json!({"code": "NOT_FOUND", "message": "not found"}))
            };
            let resp = resp.to_string();
            let _ = stream.write_all(
                format!("HTTP/1.1 {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", status, resp.len(), resp)
                    .as_bytes(),
            );
        }
    });
    format!("http://{}", addr)
}

#[test]
fn platform_upgrade_is_recorded_and_celebrated_once_when_the_daemon_had_not() {
    let dir = common::temp_test_dir("upgrade_from_platform");
    let engine = engine(&dir, Some(mock_platform()));
    let sr = "ffffffff-0000-4000-8000-000000000001";
    start(&engine, sr, "unsigned-build");
    unlock(&engine, sr, 1, "ach_one");
    assert_eq!(trophy(&engine, "ach_one").trusted_unlocked_at, None);
    assert_eq!(unlock_notifications(&engine), 1);

    // The platform says this event upgraded the achievement: recorded here and celebrated.
    let summary = engine.sync_now().expect("sync succeeds");
    assert_eq!(summary.trusted_upgrades.len(), 1);
    assert_eq!(summary.trusted_upgrades[0].canonical_achievement_id, "ach_one");
    assert_eq!(unlock_notifications(&engine), 2);
    let t = trophy(&engine, "ach_one");
    assert_eq!(t.trusted_unlocked_at.as_deref(), Some(summary.trusted_upgrades[0].unlocked_at.as_str()));
    assert_eq!(t.last_unlocked_at, summary.trusted_upgrades[0].unlocked_at);

    // Already recorded: another upgrade flag for the same achievement celebrates nothing.
    unlock(&engine, sr, 2, "ach_one");
    let again = engine.sync_now().expect("sync succeeds");
    assert!(again.trusted_upgrades.is_empty());
    assert_eq!(unlock_notifications(&engine), 2);
}

/// A journal written by a release before decision 0061 holds TRUSTED unlocks but no TRUSTED time
/// on `trophy_state`, and their sync responses were already read. Opening it records the earliest
/// non-rejected one per achievement and mode, and leaves self-reported-only rows alone.
#[test]
fn opening_an_older_journal_backfills_trusted_times_from_its_own_trusted_unlocks() {
    use onehundo_client::storage::journal::open_and_init_db;
    let dir = common::temp_test_dir("upgrade_backfill");
    let db = dir.join("onehundo_state.db");
    {
        let conn = open_and_init_db(&db).unwrap();
        for (ach, at) in [("ach_one", "2026-11-07T12:03:59Z"), ("ach_two", "2026-11-08T10:00:00Z")] {
            conn.execute(
                "INSERT INTO trophy_state (canonical_game_id, canonical_achievement_id, progression_mode,
                     first_unlocked_at, last_unlocked_at, replay_count, trust_tier, evidence_class,
                     verification_state, trusted_unlocked_at)
                 VALUES (?1, ?2, 'STANDARD', ?3, ?3, 1, 'LOCAL', 'LOCALLY_OBSERVED', 'UNVERIFIED', NULL)",
                rusqlite::params![GAME, ach, at],
            )
            .unwrap();
        }
        let mut seq = 0;
        let mut journal = |ach: &str, at: &str, class: &str, mode: &str, acceptance: Option<&str>| {
            seq += 1;
            conn.execute(
                "INSERT INTO event_journal (producer_id, session_id, sequence_number, idempotency_key,
                     canonical_game_id, event_kind, key, occurred_at, progression_mode, trust_tier,
                     evidence_class, verification_state, raw_payload, sync_state, acceptance_status,
                     created_at, trust_classification)
                 VALUES (?1, 's', ?2, ?3, ?4, 'UNLOCK_REQUEST', ?5, ?6, ?7, 'LOCAL',
                     'DIRECT_INTEGRATION_EVENT', 'UNVERIFIED', '{}', 'SYNCED', ?8, 0, ?9)",
                rusqlite::params![PRODUCER, seq, format!("k{}", seq), GAME, ach, at, mode, acceptance, class],
            )
            .unwrap();
        };
        journal("ach_one", "2026-12-02T00:00:00Z", "TRUSTED", "STANDARD", Some("REJECTED"));
        journal("ach_one", "2026-12-02T00:15:25Z", "TRUSTED", "STANDARD", Some("ACCEPTED"));
        journal("ach_one", "2026-12-02T00:05:24Z", "TRUSTED", "STANDARD", Some("ACCEPTED"));
        journal("ach_one", "2026-12-01T00:00:00Z", "TRUSTED", "SPECTATOR", None);
        journal("ach_two", "2026-12-02T00:05:24Z", "SELF_REPORTED", "STANDARD", Some("ACCEPTED"));
        // Back to how an older release left it.
        conn.execute("UPDATE trophy_state SET trusted_unlocked_at = NULL", []).unwrap();
    }
    let conn = open_and_init_db(&db).unwrap();
    let trusted = |ach: &str| -> (Option<String>, String) {
        conn.query_row(
            "SELECT trusted_unlocked_at, last_unlocked_at FROM trophy_state WHERE canonical_achievement_id = ?1",
            [ach],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    assert_eq!(trusted("ach_one"), (Some("2026-12-02T00:05:24Z".into()), "2026-12-02T00:05:24Z".into()));
    assert_eq!(trusted("ach_two"), (None, "2026-11-08T10:00:00Z".into()));
    drop(conn);
    let _ = fs::remove_dir_all(&dir);
}

/// A HELLO naming only its game resolves to the pack verified with a trusted key, not to an
/// unsigned pack of the same game whose `pack_id` sorts first.
#[test]
fn a_game_only_hello_prefers_the_trusted_pack_over_an_unsigned_one_sorting_first() {
    let dir = common::temp_test_dir("upgrade_trusted_tie");
    let unsigned = serde_json::to_vec(&manifest("test.upgrade.aaa_unsigned", "aaa-build")).unwrap();
    fs::create_dir_all(dir.join("packs")).unwrap();
    fs::write(dir.join("packs/aaa.onehundo"), common::build_test_zip(&[("manifest.json", &unsigned, 0o100644 << 16)])).unwrap();
    let engine = engine(&dir, None);
    let sid = "dddddddd-0000-4000-8000-000000000001";
    let (_, matched) = engine.start_session(
        sid.to_string(),
        PRODUCER.to_string(),
        GAME.to_string(),
        MatchQuery { canonical_game_id: Some(GAME.to_string()), ..Default::default() },
        IngestionPlane::SemanticEvent,
        ProgressionMode::Standard,
        TrustTier::VerifiedIntegration,
    );
    assert_eq!(matched.expect("the game matches").pack_id, "test.upgrade.signed");
    unlock(&engine, sid, 1, "ach_one");
    let db = engine.db.lock().unwrap();
    let class: String = db
        .query_row("SELECT trust_classification FROM event_journal WHERE key = 'ach_one'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(class, TrustClassification::Trusted.as_str());
    drop(db);
    let _ = fs::remove_dir_all(&dir);
}
