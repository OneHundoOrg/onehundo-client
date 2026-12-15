//! bbport 0.8.0, staged unsigned in `packs-staging/` until the owner signs it with
//! `onehundo-pack-2026-12b` (ADR-004 rotation 2026-12-15): the six real *The Old Hunters* trophies replace the twelve
//! placeholder rows, and builds that still send the retired `d01`..`d06` ids land on them through
//! `UNLOCK_REQUEST` rules with a `key`.

mod common;

use onehundo_client::core::config::DaemonConfig;
use onehundo_client::core::engine::DaemonEngine;
use onehundo_client::core::types::{IngestionPlane, ProgressionMode, TrustTier};
use onehundo_client::evaluation::semantic_events::SemanticEventPayload;
use onehundo_client::packs::manifest::load_pack_from_zip_bytes;
use onehundo_client::packs::matcher::MatchQuery;
use onehundo_client::storage::state::list_trophies;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

const STAGED: &str = "packs-staging/sony.bloodborne.bbport-0.8.0.onehundo";
const PRODUCER: &str = "bbport_pc_x64";
const GAME: &str = "sony.bloodborne";

fn staged() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join(STAGED)
}

#[test]
fn staged_bbport_has_the_real_old_hunters_trophies_and_no_placeholders() {
    let bytes = fs::read(staged()).expect("read staged bbport 0.8.0");
    let loaded = load_pack_from_zip_bytes(&bytes, STAGED).expect("staged bbport 0.8.0 must validate");
    assert_eq!(loaded.manifest.pack_id, "sony.bloodborne.bbport.pc");
    assert_eq!(loaded.manifest.pack_version.as_deref(), Some("0.8.0"));
    let achs = &loaded.manifest.achievements;
    assert_eq!(achs.len(), 40, "a01..a34 base game + a35..a40 The Old Hunters");
    let dlc: Vec<(&str, &str)> = achs[34..].iter().map(|a| (a.canonical_achievement_id.as_str(), a.title.as_str())).collect();
    assert_eq!(
        dlc,
        [
            ("a35", "Ludwig, the Holy Blade"),
            ("a36", "Laurence, the First Vicar"),
            ("a37", "Living Failures"),
            ("a38", "Lady Maria of the Astral Clocktower"),
            ("a39", "Orphan of Kos"),
            ("a40", "Old Hunter's Essence"),
        ]
    );
    assert!(achs.iter().all(|a| !a.canonical_achievement_id.starts_with('d')));
    for a in achs {
        let text = format!("{} {}", a.title, a.description).to_lowercase();
        assert!(!["slot", "provisional", "pending", "legacy id"].iter().any(|w| text.contains(w)), "{}", a.canonical_achievement_id);
    }
    let titles: BTreeSet<&str> = achs.iter().map(|a| a.title.as_str()).collect();
    assert_eq!(titles.len(), achs.len(), "titles are unique");
    // Unsigned until the owner signs it: it must never sit in packs/, where the bundled signed
    // 0.7.2 is the copy installs receive (an unsigned bundled pack never replaces a signed one).
    assert!(!bytes.windows(br#""signature""#.len()).any(|w| w == br#""signature""#));
    assert!(!Path::new(env!("CARGO_MANIFEST_DIR")).join("packs/sony.bloodborne.bbport-0.8.0.onehundo").exists());
}

fn event(sid: &str, seq: i64, key: &str) -> SemanticEventPayload {
    SemanticEventPayload {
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
    }
}

#[test]
fn retired_d_ids_unlock_their_old_hunters_trophy() {
    let dir = common::temp_test_dir("bbport_staged_alias");
    let packs_dir = dir.join("packs");
    fs::create_dir_all(&packs_dir).unwrap();
    fs::copy(staged(), packs_dir.join("sony.bloodborne.bbport-0.8.0.onehundo")).unwrap();
    let engine = DaemonEngine::initialize(DaemonConfig {
        config_dir: dir.join("cfg"),
        data_dir: dir.join("data"),
        packs_dirs: vec![packs_dir],
        notifications_enabled: false,
        watch_home_override: Some(dir.join("home")),
        ..Default::default()
    })
    .expect("init engine");

    let sid = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbb01";
    let (_, matched) = engine.start_session(
        sid.to_string(),
        PRODUCER.to_string(),
        GAME.to_string(),
        MatchQuery { recomp_game_id: Some("bbport".into()), ..Default::default() },
        IngestionPlane::SemanticEvent,
        ProgressionMode::Standard,
        TrustTier::Local,
    );
    assert!(matched.is_some(), "bbport must match the staged pack");
    for (seq, key) in [(1, "d03"), (2, "a35"), (3, "d06"), (4, "d99")] {
        engine.handle_plane_b_event(None, &event(sid, seq, key), "{}").expect("plane B event commits");
    }
    let unlocked: BTreeSet<String> = {
        let db = engine.db.lock().unwrap();
        list_trophies(&db, Some(GAME)).unwrap().into_iter().map(|t| t.canonical_achievement_id).collect()
    };
    // d03 -> a37 (Living Failures), d06 -> a40 (Old Hunter's Essence); unknown d99 unlocks nothing.
    assert_eq!(unlocked, BTreeSet::from(["a35".to_string(), "a37".to_string(), "a40".to_string()]));
    engine.end_session(sid);
    let _ = fs::remove_dir_all(&dir);
}
