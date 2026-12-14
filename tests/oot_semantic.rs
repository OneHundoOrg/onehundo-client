//! `nintendo.oot.longshot.pc` 0.4.0 speaks Plane B with no Longshot code in the daemon: any
//! runtime or bridge using `onehundo.h` as `longshot_pc` unlocks through the pack's
//! `UNLOCK_REQUEST` rules. As shipped (signed with `onehundo-official-2026-12`) those unlocks are
//! TRUSTED; an unsigned copy makes them SELF_REPORTED (ADR-003), and SPECTATOR never records progress.

mod common;

use ed25519_dalek::{Signer, SigningKey};
use onehundo_client::core::config::DaemonConfig;
use onehundo_client::core::engine::DaemonEngine;
use onehundo_client::core::types::{IngestionPlane, LifecycleSignal, ProgressionMode, TrustTier};
use onehundo_client::evaluation::semantic_events::SemanticEventPayload;
use onehundo_client::ipc::unix_socket::start_unix_ipc_server;
use onehundo_client::ipc::wire::{write_wire_frame, MSG_EVENT_PUBLISH, MSG_GOODBYE, MSG_HELLO, MSG_LIFECYCLE_SIGNAL};
use onehundo_client::packs::matcher::MatchQuery;
use onehundo_client::packs::signature::pack_signing_message;
use onehundo_client::storage::state::list_trophies;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

const GAME: &str = "nintendo.oot.longshot.pc";
const PRODUCER: &str = "longshot_pc";
const KEY_ID: &str = "oot-semantic-test-publisher";

fn repo_pack_entries() -> BTreeMap<String, Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("packs/nintendo.oot.longshot.pc.onehundo");
    zip_entries(fs::File::open(path).unwrap())
}

/// Stored (uncompressed) entries only, as every shipped pack archive is.
fn zip_entries(mut file: fs::File) -> BTreeMap<String, Vec<u8>> {
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    let mut out = BTreeMap::new();
    let mut i = 0;
    while i + 30 <= bytes.len() && bytes[i..i + 4] == [0x50, 0x4b, 0x03, 0x04] {
        let u16_at = |o: usize| u16::from_le_bytes([bytes[o], bytes[o + 1]]) as usize;
        let u32_at = |o: usize| u32::from_le_bytes([bytes[o], bytes[o + 1], bytes[o + 2], bytes[o + 3]]) as usize;
        assert_eq!(u16_at(i + 8), 0, "pack entries are stored");
        let size = u32_at(i + 18);
        let name_len = u16_at(i + 26);
        let extra_len = u16_at(i + 28);
        let name = String::from_utf8(bytes[i + 30..i + 30 + name_len].to_vec()).unwrap();
        let start = i + 30 + name_len + extra_len;
        out.insert(name, bytes[start..start + size].to_vec());
        i = start + size;
    }
    out
}

fn engine(dir: &Path, signed: bool) -> Arc<DaemonEngine> {
    engine_with(dir, signed, |_| {})
}

/// `edit` changes the manifest before it is signed.
fn engine_with(dir: &Path, signed: bool, edit: impl Fn(&mut Value)) -> Arc<DaemonEngine> {
    let cfg_dir = dir.join("cfg");
    let packs_dir = dir.join("packs");
    fs::create_dir_all(&cfg_dir).unwrap();
    fs::create_dir_all(&packs_dir).unwrap();
    let entries = repo_pack_entries();
    let mut manifest: Value = serde_json::from_slice(&entries["manifest.json"]).unwrap();
    edit(&mut manifest);
    if signed {
        let key = SigningKey::from_bytes(&[33u8; 32]);
        let pk: String = key.verifying_key().as_bytes().iter().map(|b| format!("{:02x}", b)).collect();
        fs::write(
            cfg_dir.join("trusted-keys.json"),
            json!({"keyring_version": "0.1.0", "keys": [{"key_id": KEY_ID, "public_key": pk, "publisher": "OoT test"}]}).to_string(),
        )
        .unwrap();
        manifest["signature"] = json!({
            "alg": "ed25519", "key_id": KEY_ID, "signer_public_key": pk,
            "canonicalization": "rfc8785-jcs", "signed_at": "2026-12-02T00:00:00Z"
        });
        let others: BTreeMap<String, Vec<u8>> =
            entries.iter().filter(|(n, _)| *n != "manifest.json").map(|(n, b)| (n.clone(), b.clone())).collect();
        let message = pack_signing_message(&manifest, &others).unwrap();
        let sig: String = key.sign(&message).to_bytes().iter().map(|b| format!("{:02x}", b)).collect();
        manifest["signature"]["sig"] = json!(sig);
    }
    let manifest = serde_json::to_vec_pretty(&manifest).unwrap();
    let mut files: Vec<(&str, &[u8], u32)> = vec![("manifest.json", &manifest, 0o100644 << 16)];
    for (name, body) in &entries {
        if name != "manifest.json" {
            files.push((name, body, 0o100644 << 16));
        }
    }
    fs::write(packs_dir.join("oot.onehundo"), common::build_test_zip(&files)).unwrap();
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

/// A HELLO the way a generic `onehundo.h` runtime sends it: game ID and producer only.
fn session(engine: &DaemonEngine, sid: &str, mode: ProgressionMode) {
    session_as(engine, sid, mode, PRODUCER);
}

fn session_as(engine: &DaemonEngine, sid: &str, mode: ProgressionMode, producer: &str) {
    let (_, matched) = engine.start_session(
        sid.to_string(),
        producer.to_string(),
        GAME.to_string(),
        MatchQuery { canonical_game_id: Some(GAME.to_string()), ..Default::default() },
        IngestionPlane::SemanticEvent,
        mode,
        TrustTier::VerifiedIntegration,
    );
    assert_eq!(matched.expect("the OoT pack matches").pack_id, GAME);
}

fn unlock(engine: &DaemonEngine, sid: &str, seq: i64, key: &str) -> Vec<String> {
    unlock_as(engine, sid, seq, key, PRODUCER)
}

fn unlock_as(engine: &DaemonEngine, sid: &str, seq: i64, key: &str, producer: &str) -> Vec<String> {
    let ev = SemanticEventPayload {
        event_type: "UNLOCK_REQUEST".into(),
        canonical_game_id: GAME.into(),
        producer_id: producer.into(),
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
    let out = engine.handle_plane_b_event(Some(sid), &ev, "{}").expect("plane B event commits");
    out.newly_unlocked.into_iter().map(|u| u.canonical_achievement_id).collect()
}

fn journal(engine: &DaemonEngine, key: &str) -> (String, String, String) {
    let db = engine.db.lock().unwrap();
    db.query_row(
        "SELECT trust_classification, verification_state, provenance_json FROM event_journal WHERE key = ?1",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

#[test]
fn the_shipped_pack_is_signed_by_the_official_key_and_unsigned_copies_are_self_reported() {
    // As shipped: signed with onehundo-official-2026-12, which the bundled keyring trusts.
    let dir = common::temp_test_dir("oot_semantic_shipped");
    let engine = engine(&dir, false);
    let sid = "0a0a0a0a-0000-4000-8000-000000000001";
    session(&engine, sid, ProgressionMode::Standard);
    assert_eq!(unlock(&engine, sid, 1, "a14"), vec!["a14".to_string()]);
    let (class, verification, provenance) = journal(&engine, "a14");
    assert_eq!((class.as_str(), verification.as_str()), ("TRUSTED", "VERIFIED"));
    let provenance: Value = serde_json::from_str(&provenance).unwrap();
    assert_eq!(provenance["pack_verification"], "VERIFIED_TRUSTED_KEY");
    assert_eq!(provenance["pack_key_id"], "onehundo-official-2026-12");
    assert_eq!(provenance["pack_version"], "0.4.0");
    let _ = fs::remove_dir_all(&dir);

    // The same archive without its signature: SELF_REPORTED, though longshot_pc is declared.
    let dir = common::temp_test_dir("oot_semantic_unsigned");
    let engine = engine_with(&dir, false, |m| {
        m.as_object_mut().unwrap().remove("signature");
    });
    session(&engine, sid, ProgressionMode::Standard);
    assert_eq!(unlock(&engine, sid, 1, "a14"), vec!["a14".to_string()]);
    let (class, verification, provenance) = journal(&engine, "a14");
    assert_eq!((class.as_str(), verification.as_str()), ("SELF_REPORTED", "VERIFIED"));
    assert_eq!(serde_json::from_str::<Value>(&provenance).unwrap()["pack_verification"], "UNSIGNED");
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn longshot_pc_unlocks_are_trusted_once_signed_and_spectator_records_nothing() {
    let dir = common::temp_test_dir("oot_semantic_signed");
    let engine = engine(&dir, true);
    let spectator = "0b0b0b0b-0000-4000-8000-000000000001";
    session(&engine, spectator, ProgressionMode::Spectator);
    assert!(unlock(&engine, spectator, 1, "a40").is_empty(), "SPECTATOR never records progress");
    let (class, _, provenance) = journal(&engine, "a40");
    assert_eq!(class, "TRUSTED", "the journal still shows how a live unlock is classified");
    let provenance: Value = serde_json::from_str(&provenance).unwrap();
    assert_eq!(provenance["source_kind"], "LIVE_RUNTIME");
    assert_eq!(provenance["pack_verification"], "VERIFIED_TRUSTED_KEY");
    assert_eq!(provenance["pack_key_id"], KEY_ID);
    assert!(list_trophies(&engine.db.lock().unwrap(), Some(GAME)).unwrap().is_empty());

    let standard = "0b0b0b0b-0000-4000-8000-000000000002";
    session(&engine, standard, ProgressionMode::Standard);
    assert_eq!(unlock(&engine, standard, 1, "a02"), vec!["a02".to_string()]);
    assert_eq!(journal(&engine, "a02").0, "TRUSTED");
    let trophies = list_trophies(&engine.db.lock().unwrap(), Some(GAME)).unwrap();
    assert!(trophies.iter().any(|t| t.canonical_achievement_id == "a02" && t.trusted_unlocked_at.is_some()));
    // An ID the pack doesn't define unlocks nothing.
    assert!(unlock(&engine, standard, 2, "a99").is_empty());
    let _ = fs::remove_dir_all(&dir);
}

/// ADR-005: on the signed pack only its declared producer is TRUSTED, and only while the pack
/// enables Plane B. The session label says the same before the first unlock.
#[test]
fn only_an_enabled_listed_producer_is_trusted_on_the_signed_pack() {
    let session_label = |engine: &DaemonEngine, sid: &str| {
        engine.sessions.lock().unwrap().get(sid).expect("session").trust_classification.as_str().to_string()
    };
    let dir = common::temp_test_dir("oot_semantic_allowlist");
    let engine = engine(&dir, true);
    let listed = "0c0c0c0c-0000-4000-8000-000000000001";
    session(&engine, listed, ProgressionMode::Standard);
    assert_eq!(session_label(&engine, listed), "TRUSTED");
    unlock(&engine, listed, 1, "a03");
    let (class, _, provenance) = journal(&engine, "a03");
    assert_eq!(class, "TRUSTED");
    assert_eq!(serde_json::from_str::<Value>(&provenance).unwrap()["ingestion_plane"], "SEMANTIC_EVENT");

    let other = "0c0c0c0c-0000-4000-8000-000000000002";
    session_as(&engine, other, ProgressionMode::Standard, "not_declared");
    assert_eq!(session_label(&engine, other), "SELF_REPORTED");
    assert_eq!(unlock_as(&engine, other, 1, "a04", "not_declared"), vec!["a04".to_string()]);
    let (class, verification, _) = journal(&engine, "a04");
    assert_eq!((class.as_str(), verification.as_str()), ("SELF_REPORTED", "PENDING"));
    let _ = fs::remove_dir_all(&dir);

    let dir = common::temp_test_dir("oot_semantic_disabled");
    let engine = engine_with(&dir, true, |m| m["profiles"]["semantic"]["enabled"] = json!(false));
    let sid = "0c0c0c0c-0000-4000-8000-000000000003";
    session(&engine, sid, ProgressionMode::Standard);
    assert_eq!(session_label(&engine, sid), "SELF_REPORTED");
    unlock(&engine, sid, 1, "a05");
    assert_eq!(journal(&engine, "a05").0, "SELF_REPORTED", "a pack that never opted into Plane B");
    let _ = fs::remove_dir_all(&dir);
}

fn session_state(engine: &DaemonEngine, sid: &str) -> (Option<String>, String) {
    let sessions = engine.sessions.lock().unwrap();
    let s = sessions.get(sid).expect("session");
    (s.fair_play_violation.clone(), s.trust_classification.as_str().to_string())
}

/// `ONEHUNDO_SIGNAL_CHEAT_TOGGLE`: a cheat or debug tool turned on is a fair-play violation
/// (`cheat_toggle`), like a save-state load. Earlier unlocks stay TRUSTED; later ones in the session
/// are SELF_REPORTED, and progress is kept.
#[test]
fn cheat_toggle_signal_makes_later_unlocks_self_reported() {
    let dir = common::temp_test_dir("oot_semantic_cheat");
    let engine = engine(&dir, true);
    let sid = "0d0d0d0d-0000-4000-8000-000000000001";
    session(&engine, sid, ProgressionMode::Standard);
    assert_eq!(unlock(&engine, sid, 1, "a06"), vec!["a06".to_string()]);
    assert_eq!(journal(&engine, "a06").0, "TRUSTED");

    engine.handle_lifecycle_signal(sid, LifecycleSignal::CheatToggle, 0).unwrap();
    assert_eq!(session_state(&engine, sid), (Some("cheat_toggle".into()), "SELF_REPORTED".into()));
    assert_eq!(unlock(&engine, sid, 2, "a07"), vec!["a07".to_string()], "progress is kept");
    assert_eq!(journal(&engine, "a07").0, "SELF_REPORTED");
    assert_eq!(journal(&engine, "a06").0, "TRUSTED", "earlier unlocks are not reclassified");

    // Resets are not violations.
    let clean = "0d0d0d0d-0000-4000-8000-000000000002";
    session(&engine, clean, ProgressionMode::Standard);
    engine.handle_lifecycle_signal(clean, LifecycleSignal::SoftReset, 0).unwrap();
    engine.handle_lifecycle_signal(clean, LifecycleSignal::HardReset, 0).unwrap();
    assert_eq!(session_state(&engine, clean), (None, "TRUSTED".into()));
    let _ = fs::remove_dir_all(&dir);
}

/// The IPC handler takes the new signal value, the reference transports' payload (value 6 plus
/// `cheat_toggle`) and the older `cheat_toggle`-only payload alike.
#[test]
fn cheat_toggle_lifecycle_payloads_over_ipc() {
    for (n, payload) in [
        r#"{"signal":6,"frame_gap_count":0}"#,
        r#"{"signal":6,"frame_gap_count":0,"cheat_toggle":true}"#,
        r#"{"signal":"CHEAT_TOGGLE"}"#,
        r#"{"signal":1,"frame_gap_count":0,"cheat_toggle":true}"#,
    ]
    .iter()
    .enumerate()
    {
        let dir = common::temp_test_dir("oot_semantic_cheat_ipc");
        let engine = engine(&dir, true);
        let sock = dir.join("oh.sock");
        let shutdown = Arc::new(AtomicBool::new(false));
        let server = start_unix_ipc_server(Arc::clone(&engine), &sock, Arc::clone(&shutdown)).unwrap();
        let sid = format!("0e0e0e0e-0000-4000-8000-00000000000{}", n);
        let mut stream = UnixStream::connect(&sock).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let hello = json!({"canonical_game_id": GAME, "producer_id": PRODUCER, "session_id": sid,
                           "plane": 2, "progression_mode": 1, "trust_tier": 2}).to_string();
        let (_, ack) = common::send_and_recv(&mut stream, MSG_HELLO, 0, &hello);
        assert!(ack.contains(&sid), "{}", ack);
        write_wire_frame(&mut stream, MSG_LIFECYCLE_SIGNAL, 0, payload.as_bytes()).unwrap();
        // Frames on one connection are handled in order: once this event is acked, so is the signal.
        let ev = json!({"event_type": "UNLOCK_REQUEST", "canonical_game_id": GAME, "producer_id": PRODUCER,
                        "session_id": sid, "sequence_number": 1, "key": "a08", "int_value": 1}).to_string();
        let (_, ack) = common::send_and_recv(&mut stream, MSG_EVENT_PUBLISH, 1, &ev);
        assert!(ack.contains("\"status\":\"ok\""), "{}", ack);
        assert_eq!(session_state(&engine, &sid), (Some("cheat_toggle".into()), "SELF_REPORTED".into()), "{}", payload);
        assert_eq!(journal(&engine, "a08").0, "SELF_REPORTED", "{}", payload);
        write_wire_frame(&mut stream, MSG_GOODBYE, 0, b"").unwrap();
        shutdown.store(true, Ordering::Relaxed);
        drop(stream);
        let _ = server.join();
        let _ = fs::remove_dir_all(&dir);
    }
}

