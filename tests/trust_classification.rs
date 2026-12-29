//! TRUSTED vs. SELF_REPORTED (`daemon/core/trust.rs`; protocol `server-and-ecosystem.md` §4):
//! the protocol's conformance cases, live Plane A/B events with real and hand-set pack status,
//! Plane C imports, fair-play violations, and journals that predate the trust columns.

mod common;

use onehundo_client::ui::desktop::app::OneHundoApp;
use onehundo_client::ui::desktop::tray::TrayModel;
use onehundo_client::ui::desktop::trust_view::UnlockTrust;
use ed25519_dalek::{Signer, SigningKey};
use onehundo_client::core::config::DaemonConfig;
use onehundo_client::core::engine::DaemonEngine;
use onehundo_client::core::trust::{derive_trust_classification, EventProvenance, SourceKind, TrustClassification};
use onehundo_client::core::types::{
    EventKind, EvidenceClass, FairPlayViolation, IngestionPlane, LifecycleSignal, ProgressionMode, TrustTier,
    VerificationState,
};
use onehundo_client::evaluation::semantic_events::SemanticEventPayload;
use onehundo_client::packs::manifest::{validate_and_parse_manifest, LoadedPack, MemoryConditionSpec, MemoryRule};
use onehundo_client::packs::matcher::MatchQuery;
use onehundo_client::packs::signature::{pack_signing_message, PackVerification, PackVerificationStatus};
use onehundo_client::storage::journal::{fetch_pending_sync_events, open_and_init_db, query_journal_stats};
use onehundo_client::ui::game_health::render_game_health_html;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const SEED: [u8; 32] = [11u8; 32];
const KEY_ID: &str = "trust-test-publisher";
const PRODUCER: &str = "trust_test_port";

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn semantic_manifest(pack_id: &str, build_id: &str) -> Value {
    json!({
        "manifest_version": "0.1.0",
        "pack_id": pack_id,
        "pack_version": "1.0.0",
        "canonical_game_id": "test.trust",
        "title": "Trust Test",
        "matchers": [{"matcher_type": "build_id", "value": build_id}],
        "profiles": {"semantic": {"enabled": true, "producer_ids": [PRODUCER]}},
        "achievements": [
            {"canonical_achievement_id": "ach_one", "title": "One", "description": "First.", "points": 10,
             "supported_modes": ["STANDARD", "ENCORE"], "minimum_trust_tier": "LOCAL"},
            {"canonical_achievement_id": "ach_two", "title": "Two", "description": "Second.", "points": 10,
             "supported_modes": ["STANDARD", "ENCORE"], "minimum_trust_tier": "LOCAL"}
        ]
    })
}

fn signed_zip(mut manifest: Value, seed: &[u8; 32]) -> Vec<u8> {
    let key = SigningKey::from_bytes(seed);
    manifest["signature"] = json!({
        "alg": "ed25519", "key_id": KEY_ID, "signer_public_key": hex(key.verifying_key().as_bytes()),
        "canonicalization": "rfc8785-jcs", "signed_at": "2026-11-29T00:00:00Z"
    });
    let message = pack_signing_message(&manifest, &BTreeMap::new()).unwrap();
    manifest["signature"]["sig"] = json!(hex(&key.sign(&message).to_bytes()));
    let bytes = serde_json::to_vec(&manifest).unwrap();
    common::build_test_zip(&[("manifest.json", &bytes, 0o100644 << 16)])
}

/// Engine whose keyring trusts `SEED` under `KEY_ID`, with three packs: signed by the trusted
/// key, signed by an unknown key, and unsigned.
fn engine_with_packs(dir: &Path) -> std::sync::Arc<DaemonEngine> {
    let cfg_dir = dir.join("cfg");
    let packs_dir = dir.join("packs");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(&packs_dir).unwrap();
    let pk = hex(SigningKey::from_bytes(&SEED).verifying_key().as_bytes());
    fs::write(
        cfg_dir.join("trusted-keys.json"),
        json!({"keyring_version": "0.1.0", "keys": [{"key_id": KEY_ID, "public_key": pk, "publisher": "Trust Test"}]}).to_string(),
    )
    .unwrap();
    fs::write(packs_dir.join("trusted.onehundo"), signed_zip(semantic_manifest("test.trust.signed", "trusted-build"), &SEED)).unwrap();
    fs::write(packs_dir.join("unknown.onehundo"), signed_zip(semantic_manifest("test.trust.unknown", "unknown-build"), &[12u8; 32])).unwrap();
    let unsigned = serde_json::to_vec(&semantic_manifest("test.trust.unsigned", "unsigned-build")).unwrap();
    fs::write(packs_dir.join("unsigned.onehundo"), common::build_test_zip(&[("manifest.json", &unsigned, 0o100644 << 16)])).unwrap();

    let cfg = DaemonConfig {
        config_dir: cfg_dir,
        data_dir: dir.join("data"),
        packs_dirs: vec![packs_dir],
        notifications_enabled: false,
        watch_home_override: Some(dir.join("home")),
        ..Default::default()
    };
    DaemonEngine::initialize(cfg).expect("init engine")
}

fn start_semantic(engine: &DaemonEngine, sid: &str, build: &str, trust: TrustTier) {
    let (info, matched) = engine.start_session(
        sid.to_string(),
        PRODUCER.to_string(),
        "test.trust".to_string(),
        MatchQuery { build_id: Some(build.to_string()), ..Default::default() },
        IngestionPlane::SemanticEvent,
        ProgressionMode::Standard,
        trust,
    );
    assert!(matched.is_some(), "{} must match a pack", build);
    assert_eq!(info.session_id, sid);
}

fn unlock(engine: &DaemonEngine, sid: &str, seq: i64, key: &str) {
    let ev = SemanticEventPayload {
        event_type: "UNLOCK_REQUEST".into(),
        canonical_game_id: "test.trust".into(),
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
    engine.handle_plane_b_event(None, &ev, "{}").expect("plane B event commits");
}

/// (session_id, sequence_number) → (trust_classification, provenance) from the sync outbox.
fn outbox(engine: &DaemonEngine) -> Vec<(String, i64, TrustClassification, Option<EventProvenance>)> {
    let db = engine.db.lock().unwrap();
    fetch_pending_sync_events(&db, 500)
        .unwrap()
        .into_iter()
        .map(|r| (r.session_id, r.sequence_number, r.trust_classification, r.provenance))
        .collect()
}

#[test]
fn live_plane_b_with_trusted_key_pack_is_trusted_and_others_self_reported() {
    let dir = common::temp_test_dir("trust_plane_b");
    let engine = engine_with_packs(&dir);
    let trusted = "aaaaaaaa-0000-4000-8000-000000000001";
    let unknown = "aaaaaaaa-0000-4000-8000-000000000002";
    let unsigned = "aaaaaaaa-0000-4000-8000-000000000003";
    let local = "aaaaaaaa-0000-4000-8000-000000000004";
    start_semantic(&engine, trusted, "trusted-build", TrustTier::VerifiedIntegration);
    start_semantic(&engine, unknown, "unknown-build", TrustTier::VerifiedIntegration);
    start_semantic(&engine, unsigned, "unsigned-build", TrustTier::VerifiedIntegration);
    // A LOCAL trust tier doesn't stop TRUSTED: the label is separate from the four dimensions.
    start_semantic(&engine, local, "trusted-build", TrustTier::Local);
    unlock(&engine, trusted, 1, "ach_one");
    unlock(&engine, unknown, 1, "ach_one");
    unlock(&engine, unsigned, 1, "ach_one");
    unlock(&engine, local, 1, "ach_two");

    let rows = outbox(&engine);
    let get = |sid: &str| rows.iter().find(|r| r.0 == sid).expect("the session has an outbox row");
    let t = get(trusted);
    assert_eq!(t.2, TrustClassification::Trusted);
    let prov = t.3.as_ref().unwrap();
    assert_eq!(prov.source_kind, SourceKind::LiveRuntime);
    assert_eq!(prov.pack_id.as_deref(), Some("test.trust.signed"));
    assert_eq!(prov.pack_version.as_deref(), Some("1.0.0"));
    assert_eq!(prov.pack_verification, Some(PackVerificationStatus::VerifiedTrustedKey));
    assert_eq!(prov.pack_key_id.as_deref(), Some(KEY_ID));
    assert_eq!(prov.pack_sha256.as_ref().map(String::len), Some(64));
    assert_eq!(get(local).2, TrustClassification::Trusted);
    assert_eq!(get(unknown).2, TrustClassification::SelfReported);
    assert_eq!(get(unknown).3.as_ref().unwrap().pack_verification, Some(PackVerificationStatus::VerifiedUnknownKey));
    assert_eq!(get(unsigned).2, TrustClassification::SelfReported);
    assert_eq!(get(unsigned).3.as_ref().unwrap().pack_verification, Some(PackVerificationStatus::Unsigned));

    // Diagnostics: sessions carry pack status and classification; Game Health shows them.
    let health = engine.health_snapshot().unwrap();
    assert_eq!(health.trusted_events_count, 2);
    let s = health.sessions.iter().find(|s| s.session_id == unknown).unwrap();
    assert_eq!(s.trust_classification, TrustClassification::SelfReported);
    assert_eq!(s.pack_verification, Some(PackVerificationStatus::VerifiedUnknownKey));
    let html = render_game_health_html(&health);
    assert!(html.contains("Unlocks count as"));
    assert!(html.contains("Self-reported (pack signed, unknown key)"), "Game Health names why");
    assert!(html.contains("trusted events: 2"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn fair_play_violation_makes_later_unlocks_self_reported_even_in_local_sessions() {
    let dir = common::temp_test_dir("trust_fair_play");
    let engine = engine_with_packs(&dir);
    for (sid, tier) in [
        ("bbbbbbbb-0000-4000-8000-000000000001", TrustTier::VerifiedIntegration),
        ("bbbbbbbb-0000-4000-8000-000000000002", TrustTier::Local),
    ] {
        start_semantic(&engine, sid, "trusted-build", tier);
        unlock(&engine, sid, 1, "ach_one");
        engine.apply_fair_play_violation(sid, FairPlayViolation::SaveStateLoad);
        unlock(&engine, sid, 2, "ach_two");
        let rows = outbox(&engine);
        let class = |seq: i64| rows.iter().find(|r| r.0 == sid && r.1 == seq).unwrap().2;
        assert_eq!(class(1), TrustClassification::Trusted, "{:?} before violation", tier);
        assert_eq!(class(2), TrustClassification::SelfReported, "{:?} after violation", tier);
        let health = engine.health_snapshot().unwrap();
        let s = health.sessions.iter().find(|s| s.session_id == sid).unwrap();
        assert_eq!(s.fair_play_violation.as_deref(), Some(FairPlayViolation::SaveStateLoad.as_str()));
        assert_eq!(s.trust_classification, TrustClassification::SelfReported);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn plane_b_event_without_a_session_is_self_reported() {
    let dir = common::temp_test_dir("trust_no_session");
    let engine = engine_with_packs(&dir);
    unlock(&engine, "cccccccc-0000-4000-8000-000000000001", 1, "ach_one");
    assert_eq!(outbox(&engine)[0].2, TrustClassification::SelfReported);
    let _ = fs::remove_dir_all(&dir);
}

fn plane_a_pack_with_memory(status: PackVerificationStatus, memory_enabled: bool) -> LoadedPack {
    let manifest = validate_and_parse_manifest(
        &json!({
            "manifest_version": "0.1.0", "pack_id": "test.trust.planea", "pack_version": "0.1.0",
            "canonical_game_id": "test.trust.planea", "title": "Trust Plane A",
            "matchers": [{"matcher_type": "rom_hash", "value": "feedface"}],
            "profiles": {"memory": {"enabled": memory_enabled, "architecture": "mips", "regions": [{"region_name": "ram", "guest_base_address": "0x0", "size_bytes": 64}]}},
            "achievements": [{"canonical_achievement_id": "flag_set", "title": "Flag", "description": "Set.", "points": 5,
                              "supported_modes": ["STANDARD"], "minimum_trust_tier": "LOCAL"}]
        })
        .to_string(),
        None,
    )
    .unwrap();
    let rule = MemoryRule {
        achievement_id: "flag_set".into(),
        memaddr: None,
        conditions: vec![MemoryConditionSpec {
            region_id: 0,
            address: "0x00".into(),
            size: "u8".into(),
            op: "==".into(),
            value: Some(1),
            compare_delta: false,
            kind: "normal".into(),
            required_hits: 0,
            lhs_type: None,
            rhs_type: None,
            rhs_region_id: None,
            rhs_address: None,
            rhs_size: None,
        }],
        alt_groups: vec![],
    };
    LoadedPack {
        manifest,
        semantic_rules: vec![],
        memory_rules: vec![rule],
        memory_stats: vec![],
        save_watchers: vec![],
        pack_sha256: "c".repeat(64),
        mapped_oap_edition: None,
        source_path: "in-memory".into(),
        verification: PackVerification { status, key_id: Some(KEY_ID.into()), ..PackVerification::default() },
    }
}

#[test]
fn live_plane_a_follows_pack_status() {
    for (status, memory_enabled, want) in [
        (PackVerificationStatus::VerifiedTrustedKey, true, TrustClassification::Trusted),
        (PackVerificationStatus::VerifiedTrustedKey, false, TrustClassification::SelfReported),
        (PackVerificationStatus::InvalidSignature, true, TrustClassification::SelfReported),
    ] {
        let dir = common::temp_test_dir("trust_plane_a");
        let cfg = DaemonConfig {
            config_dir: dir.join("cfg"),
            data_dir: dir.join("data"),
            packs_dirs: vec![],
            notifications_enabled: false,
            ..Default::default()
        };
        let engine = DaemonEngine::initialize(cfg).unwrap();
        engine.packs.lock().unwrap().insert_pack(plane_a_pack_with_memory(status, memory_enabled));
        let sid = "dddddddd-0000-4000-8000-000000000001";
        let (session, _) = engine.start_session(
            sid.into(),
            "mupen64".into(),
            "test.trust.planea".into(),
            MatchQuery { rom_hash: Some("feedface".into()), ..Default::default() },
            IngestionPlane::MemoryArena,
            ProgressionMode::Standard,
            TrustTier::Local,
        );
        assert_eq!(session.memory_profile_allowed, memory_enabled);
        assert_eq!(session.trust_classification, want, "{:?} memory={}", status, memory_enabled);
        engine.register_plane_a_region(sid, 0, 0);
        let mut ram = vec![0u8; 64];
        engine.handle_plane_a_frame(sid, 1, LifecycleSignal::NormalFrame, 0, &ram).unwrap();
        ram[0] = 1;
        let out = engine.handle_plane_a_frame(sid, 2, LifecycleSignal::NormalFrame, 0, &ram).unwrap();
        let rows = outbox(&engine);
        if memory_enabled {
            assert_eq!(out.unlocked_achievements, vec!["flag_set"]);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].2, want, "{:?} memory={}", status, memory_enabled);
            let prov = rows[0].3.as_ref().unwrap();
            assert_eq!(prov.source_kind, SourceKind::LiveRuntime);
            assert_eq!(prov.pack_verification, Some(status));
        } else {
            assert!(out.unlocked_achievements.is_empty(), "disabled memory profile does not evaluate rules");
            assert!(rows.is_empty());
        }
        let _ = fs::remove_dir_all(&dir);
    }
}

fn observation(id: &str, extra: Option<(&str, &str)>) -> String {
    let mut rec = json!({
        "schema_version": "0.1.0", "observation_id": id, "canonical_game_id": "test.trust",
        "observer_id": "longshot_progress_sav", "source_type": "save_file", "observed_at": "2026-11-29T10:00:00Z",
        "record_kind": "ACHIEVEMENT_EVIDENCE", "key": "ach_one", "unlocked": true, "progression_mode": "STANDARD",
        "trust_tier": "LOCAL", "evidence_class": "LOCALLY_OBSERVED", "verification_state": "UNVERIFIED"
    });
    if let Some((k, v)) = extra {
        rec[k] = json!(v);
    }
    rec.to_string()
}

#[test]
fn plane_c_imports_are_always_self_reported() {
    let dir = common::temp_test_dir("trust_plane_c");
    let engine = engine_with_packs(&dir);
    // Submitted JSON: MANUAL. Even with a trusted pack for the game, never TRUSTED.
    engine
        .import_plane_c_json(&observation("eeeeeeee-0000-4000-8000-000000000001", Some(("trust_classification", "SELF_REPORTED"))))
        .unwrap();
    let err = engine
        .import_plane_c_json(&observation("eeeeeeee-0000-4000-8000-000000000002", Some(("trust_classification", "TRUSTED"))))
        .unwrap_err();
    assert!(err.contains("SELF_REPORTED"), "{}", err);
    // A file read from disk: FILE_IMPORT.
    let file = dir.join("export.oh-obs.json");
    fs::write(&file, observation("eeeeeeee-0000-4000-8000-000000000003", None)).unwrap();
    engine.import_plane_c_path(&file, None, None, false).unwrap();

    let rows = outbox(&engine);
    assert_eq!(rows.len(), 2);
    for (sid, kind) in [
        ("eeeeeeee-0000-4000-8000-000000000001", SourceKind::Manual),
        ("eeeeeeee-0000-4000-8000-000000000003", SourceKind::FileImport),
    ] {
        let row = rows.iter().find(|r| r.0 == sid).unwrap();
        assert_eq!(row.2, TrustClassification::SelfReported);
        assert_eq!(row.3.as_ref().unwrap().source_kind, kind);
    }
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn journals_from_before_trust_columns_migrate_as_self_reported() {
    let dir = common::temp_test_dir("trust_migration");
    let db_path = dir.join("old.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE event_journal (
                id INTEGER PRIMARY KEY AUTOINCREMENT, producer_id TEXT NOT NULL, session_id TEXT NOT NULL,
                sequence_number INTEGER NOT NULL, idempotency_key TEXT NOT NULL, canonical_game_id TEXT NOT NULL,
                event_kind TEXT NOT NULL, key TEXT NOT NULL, int_value INTEGER, float_value REAL, string_value TEXT,
                occurred_at TEXT NOT NULL, progression_mode TEXT NOT NULL, trust_tier TEXT NOT NULL,
                evidence_class TEXT NOT NULL, verification_state TEXT NOT NULL, raw_payload TEXT NOT NULL,
                sync_state TEXT NOT NULL DEFAULT 'PENDING', receipt_status TEXT, acceptance_status TEXT,
                rejection_reason TEXT, synced_at INTEGER, created_at INTEGER NOT NULL,
                UNIQUE(producer_id, session_id, sequence_number));
             INSERT INTO event_journal (producer_id, session_id, sequence_number, idempotency_key, canonical_game_id,
                event_kind, key, occurred_at, progression_mode, trust_tier, evidence_class, verification_state,
                raw_payload, created_at)
             VALUES ('p', 'ffffffff-0000-4000-8000-000000000001', 1, 'p:s:1', 'test.trust', 'UNLOCK_REQUEST', 'ach_one',
                '2026-11-01T00:00:00Z', 'STANDARD', 'VERIFIED_INTEGRATION', 'DIRECT_INTEGRATION_EVENT', 'VERIFIED', '{}', 0);",
        )
        .unwrap();
    }
    let conn = open_and_init_db(&db_path).unwrap();
    let rows = fetch_pending_sync_events(&conn, 10).unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].trust_classification, TrustClassification::SelfReported);
    assert!(rows[0].provenance.is_none());
    assert_eq!(query_journal_stats(&conn).unwrap().trusted_count, 0);
    drop(conn);
    open_and_init_db(&db_path).expect("migration is idempotent");
    let _ = fs::remove_dir_all(&dir);
}

fn parse<T: serde::de::DeserializeOwned>(v: &Value) -> T {
    serde_json::from_value(v.clone()).unwrap()
}

#[test]
fn protocol_trust_cases_match_the_daemon_rule() {
    let path = common::protocol_root().join("conformance/fixtures/trust/classification-cases.json");
    let fixture: Value = serde_json::from_str(&fs::read_to_string(&path).expect("classification-cases.json")).unwrap();
    let cases = fixture["cases"].as_array().unwrap();
    assert!(cases.len() >= 30, "ADR-005, memory opt-in, and CHEAT_TOGGLE cases present");
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let event_kind = EventKind::from_str_strict(case["event_kind"].as_str().unwrap()).unwrap();
        let evidence = EvidenceClass::from_str_strict(case["evidence_class"].as_str().unwrap()).unwrap();
        let verification = VerificationState::from_str_strict(case["verification_state"].as_str().unwrap()).unwrap();
        let provenance: EventProvenance = parse(&case["provenance"]);
        // Lifecycle signals the session sent first: the daemon's own mapping decides which are violations.
        let violated = case["session_lifecycle_signals"].as_array().is_some_and(|signals| {
            signals.iter().any(|sig| {
                LifecycleSignal::from_str_strict(sig.as_str().unwrap())
                    .expect("known lifecycle signal")
                    .fair_play_violation()
                    .is_some()
            })
        });
        let clean = case["session_fair_play_clean"].as_bool().unwrap() && !violated;
        // ADR-005 (amended 2026-12-29): Plane A requires profiles.memory.enabled; Plane B (and
        // missing plane) requires profiles.semantic.enabled with producer_id listed.
        let allowed = if provenance.ingestion_plane == Some(IngestionPlane::MemoryArena) {
            case["pack_memory"]["enabled"] == true
        } else {
            let semantic = &case["pack_semantic"];
            let producer = &case["producer_id"];
            semantic["enabled"] == true
                && semantic["producer_ids"].as_array().is_some_and(|ids| ids.contains(producer))
        };
        let got = derive_trust_classification(event_kind, evidence, verification, &provenance, clean, allowed);
        assert_eq!(got.as_str(), case["expected"]["daemon"].as_str().unwrap(), "{}", name);
    }
}

/// What the tray shows and the Status tab and Library lines for the test game.
fn shown(engine: &DaemonEngine) -> (String, UnlockTrust) {
    let snap = engine.health_snapshot().unwrap();
    // Through JSON, as an attached app reads it.
    let snap = serde_json::from_value(serde_json::to_value(&snap).unwrap()).unwrap();
    let (label, detail, trust) = OneHundoApp::extract_active_tray_info(&snap);
    let mut tray = TrayModel::new(false, true, false, false);
    tray.sync_state(false, true, false, label, detail, trust.clone());
    let trust = trust.expect("a game is tracked");
    assert_eq!(trust, UnlockTrust::for_game(&snap, "test.trust"));
    (tray.menu_status_label(), trust)
}

#[test]
fn desktop_says_what_unlocks_count_as_before_the_first_one() {
    let dir = common::temp_test_dir("trust_view");
    let engine = engine_with_packs(&dir);
    let sid = "dddddddd-dddd-4ddd-8ddd-dddddddddd01";

    start_semantic(&engine, sid, "trusted-build", TrustTier::Local);
    let (tray, trust) = shown(&engine);
    assert_eq!(tray, "● Tracking: Trust Test (verified)");
    assert_eq!(trust.label(), "Unlocks count as: Verified");
    assert_eq!(trust, UnlockTrust::Trusted { pack: format!("Pack 1.0.0 · {KEY_ID}") });
    assert_eq!(engine.health_snapshot().unwrap().trusted_events_count, 0, "nothing unlocked yet");

    let self_reported = |reason: &str| {
        let (tray, trust) = shown(&engine);
        assert_eq!(tray, "● Tracking: Trust Test (self-reported)");
        assert!(!trust.is_trusted());
        assert_eq!(trust.label(), format!("Unlocks count as: Self-reported ({reason})"));
    };

    engine.set_progression_mode(Some(sid), ProgressionMode::Spectator);
    self_reported("spectator mode");
    engine.set_progression_mode(Some(sid), ProgressionMode::Standard);
    assert!(shown(&engine).1.is_trusted());

    // A second, self-reported session of the same game: never claim more than both.
    let other = "dddddddd-dddd-4ddd-8ddd-dddddddddd02";
    start_semantic(&engine, other, "unsigned-build", TrustTier::Local);
    self_reported("unsigned pack");
    engine.end_session(other);
    assert!(shown(&engine).1.is_trusted());

    engine.apply_fair_play_violation(sid, FairPlayViolation::CheatToggle);
    self_reported("fair-play violation");
    engine.end_session(sid);

    start_semantic(&engine, "dddddddd-dddd-4ddd-8ddd-dddddddddd03", "unknown-build", TrustTier::Local);
    self_reported("pack signed with an unknown key");
    engine.end_session("dddddddd-dddd-4ddd-8ddd-dddddddddd03");

    engine.start_session(
        "dddddddd-dddd-4ddd-8ddd-dddddddddd04".to_string(),
        PRODUCER.to_string(),
        "test.trust".to_string(),
        MatchQuery { build_id: Some("no-such-build".to_string()), ..Default::default() },
        IngestionPlane::SemanticEvent,
        ProgressionMode::Standard,
        TrustTier::Local,
    );
    self_reported("no pack matched");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_running_game_with_no_session_is_self_reported_whatever_its_pack() {
    let dir = common::temp_test_dir("trust_view_no_session");
    let engine = engine_with_packs(&dir);
    let sid = "dddddddd-dddd-4ddd-8ddd-dddddddddd05";
    start_semantic(&engine, sid, "trusted-build", TrustTier::Local);
    let mut snap = engine.health_snapshot().unwrap();
    assert!(UnlockTrust::for_game(&snap, "test.trust").is_trusted());

    // Only the process was detected, as with a port built without its OneHundo hook.
    snap.sessions.clear();
    let reason = |snap: &_| UnlockTrust::for_game(snap, "test.trust").label();
    assert_eq!(reason(&snap), "Unlocks count as: Self-reported (no live game connection)");
    snap.active_trackings[0].pack_id = "test.trust.unsigned".into();
    assert_eq!(reason(&snap), "Unlocks count as: Self-reported (unsigned pack)");
    snap.active_trackings[0].pack_id = "steam".into();
    assert_eq!(reason(&snap), "Unlocks count as: Self-reported (no pack matched)");
    snap.active_progression_mode = ProgressionMode::Spectator;
    assert_eq!(reason(&snap), "Unlocks count as: Self-reported (spectator mode)");

    // The daemon's own word is never upgraded.
    let mut snap = engine.health_snapshot().unwrap();
    snap.sessions[0].trust_classification = TrustClassification::SelfReported;
    assert_eq!(reason(&snap), "Unlocks count as: Self-reported (session not verified)");
    let _ = fs::remove_dir_all(&dir);
}
