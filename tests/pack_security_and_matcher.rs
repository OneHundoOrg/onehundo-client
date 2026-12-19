mod common;

use onehundo_client::packs::manifest::load_pack_from_zip_bytes;
use onehundo_client::packs::matcher::{MatchQuery, PackRegistry};
use std::fs;
use std::path::Path;

const VALID_MANIFEST: &str = r#"{
  "manifest_version": "0.1.0",
  "pack_id": "test.security.pack",
  "canonical_game_id": "test.game",
  "title": "Security Test Pack",
  "matchers": [
    {"matcher_type": "sidecar_uuid", "value": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"},
    {"matcher_type": "rom_hash", "value": "deadbeef01", "region": "USA"},
    {"matcher_type": "build_id", "value": "build-123"}
  ],
  "profiles": {"semantic": {"enabled": true, "producer_ids": ["test_prod"]}},
  "achievements": [{
    "canonical_achievement_id": "ach_one",
    "title": "One",
    "description": "Test",
    "points": 10,
    "supported_modes": ["STANDARD"],
    "minimum_trust_tier": "LOCAL"
  }]
}"#;

#[test]
fn validates_protocol_fixture_bbport_pack() {
    let pack_path = common::protocol_root()
        .join("conformance/fixtures/packs/bbport_sample.onehundo");
    let bytes = fs::read(&pack_path).expect("read bbport_sample.onehundo");
    let loaded = load_pack_from_zip_bytes(&bytes, &pack_path.display().to_string())
        .expect("bbport_sample.onehundo must validate");
    assert_eq!(loaded.manifest.canonical_game_id, "sony.bloodborne");
    assert_eq!(loaded.semantic_rules.len(), 1);
    assert_eq!(loaded.semantic_rules[0].achievement_id, "ach_cleric_beast");
}

#[test]
fn validates_bloodborne_bbport_production_pack() {
    let pack_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("packs/sony.bloodborne.bbport.onehundo");
    let bytes = fs::read(&pack_path).expect("read sony.bloodborne.bbport.onehundo");
    let loaded = load_pack_from_zip_bytes(&bytes, &pack_path.display().to_string())
        .expect("sony.bloodborne.bbport.onehundo must validate");
    assert_eq!(loaded.manifest.pack_id, "sony.bloodborne.bbport.pc");
    assert_eq!(loaded.manifest.canonical_game_id, "sony.bloodborne");
    // 0.8.0: a01..a34 base game + a35..a40 The Old Hunters (decision 0070; was 46 with placeholders).
    assert_eq!(loaded.manifest.pack_version.as_deref(), Some("0.8.0"));
    assert_eq!(loaded.manifest.achievements.len(), 40);
    assert!(loaded.semantic_rules.len() >= 4);

    let mut reg = PackRegistry::new();
    reg.insert_pack(loaded);
    let (_, matched) = reg
        .match_pack(&MatchQuery {
            canonical_game_id: Some("sony.bloodborne".into()),
            sidecar_uuid: None,
            rom_hash: None,
            recomp_game_id: Some("bbport".into()),
            build_id: Some("bbport-0.7-v1.09".into()),
            asset_archive_hash: None,
            platform_id: Some("CUSA03173".into()),
            region: None,
            ..Default::default()
        })
        .expect("bbport query must match sony.bloodborne.bbport.pc");
    assert_eq!(matched.pack_id, "sony.bloodborne.bbport.pc");
    assert_eq!(matched.canonical_game_id, "sony.bloodborne");
}

#[test]
fn validates_oot_longshot_production_pack() {
    let pack_path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("packs/nintendo.oot.longshot.pc.onehundo");
    let bytes = fs::read(&pack_path).expect("read nintendo.oot.longshot.pc.onehundo");
    let loaded = load_pack_from_zip_bytes(&bytes, &pack_path.display().to_string())
        .expect("nintendo.oot.longshot.pc.onehundo must validate");
    assert_eq!(loaded.manifest.pack_id, "nintendo.oot.longshot.pc");
    assert_eq!(loaded.manifest.canonical_game_id, "nintendo.oot.longshot.pc");
    assert_eq!(
        loaded.mapped_oap_edition.as_deref(),
        Some("nintendo-provisional-oot-switch2")
    );
    assert_eq!(loaded.manifest.pack_version.as_deref(), Some("0.4.1"));
    // a01-a13 keep their IDs and catalog mapping (decision 0055); a14-a43 are catalog subsets.
    assert_eq!(loaded.manifest.achievements.len(), 43);
    assert_eq!(loaded.manifest.achievements[0].canonical_achievement_id, "a01");
    assert_eq!(loaded.manifest.achievements[0].title, "It works, it works!");
    assert_eq!(loaded.manifest.achievements[12].canonical_achievement_id, "a13");
    // Plane B: any runtime speaking onehundo.h as `longshot_pc` unlocks by UNLOCK_REQUEST, with
    // one rule per achievement; Plane C keeps watching progress.sav.
    let semantic = loaded.manifest.profiles.semantic.as_ref().expect("semantic profile");
    assert!(semantic.enabled);
    assert_eq!(semantic.producer_ids, vec!["longshot_pc".to_string()]);
    assert_eq!(loaded.semantic_rules.len(), 43);
    for (rule, ach) in loaded.semantic_rules.iter().zip(&loaded.manifest.achievements) {
        assert_eq!(rule.event, "UNLOCK_REQUEST");
        assert_eq!(rule.achievement_id, ach.canonical_achievement_id);
    }
    assert!(loaded.manifest.profiles.observation.as_ref().is_some_and(|o| o.enabled));

    let mut reg = PackRegistry::new();
    reg.insert_pack(loaded);
    let (_, matched) = reg
        .match_pack(&MatchQuery {
            canonical_game_id: Some("nintendo.oot.longshot.pc".into()),
            sidecar_uuid: None,
            rom_hash: None,
            recomp_game_id: Some("longshot".into()),
            build_id: None,
            asset_archive_hash: None,
            platform_id: Some("provisional:oot-switch2".into()),
            region: None,
            ..Default::default()
        })
        .expect("longshot query must match nintendo.oot.longshot.pc");
    assert_eq!(matched.pack_id, "nintendo.oot.longshot.pc");
    assert_eq!(matched.canonical_game_id, "nintendo.oot.longshot.pc");
}

#[test]
fn rejects_zip_slip_symlink_and_executables() {
    let zip_slip = common::build_test_zip(&[
        ("manifest.json", VALID_MANIFEST.as_bytes(), 0o100644 << 16),
        ("../../etc/passwd.json", b"{}", 0o100644 << 16),
    ]);
    let err = load_pack_from_zip_bytes(&zip_slip, "slip.onehundo").unwrap_err();
    assert!(err.contains("traversal"), "unexpected: {}", err);

    let symlink = common::build_test_zip(&[
        ("manifest.json", VALID_MANIFEST.as_bytes(), 0o100644 << 16),
        ("assets/evil.json", b"/etc/passwd", 0o120777 << 16),
    ]);
    let err = load_pack_from_zip_bytes(&symlink, "sym.onehundo").unwrap_err();
    assert!(err.contains("symbolic link"), "unexpected: {}", err);

    let exe = common::build_test_zip(&[
        ("manifest.json", VALID_MANIFEST.as_bytes(), 0o100644 << 16),
        ("payload.sh", b"#!/bin/sh", 0o100755 << 16),
    ]);
    let err = load_pack_from_zip_bytes(&exe, "exe.onehundo").unwrap_err();
    assert!(err.contains("disallowed file extension"), "unexpected: {}", err);
}

#[test]
fn enforces_deterministic_matcher_precedence() {
    let pack_a = load_pack_from_zip_bytes(
        &common::build_test_zip(&[("manifest.json", VALID_MANIFEST.as_bytes(), 0o100644 << 16)]),
        "a.onehundo",
    )
    .unwrap();

    let manifest_b = r#"{
      "manifest_version": "0.1.0",
      "pack_id": "test.rom.priority",
      "canonical_game_id": "test.game.b",
      "title": "ROM Priority Pack",
      "matchers": [
        {"matcher_type": "rom_hash", "value": "cafebabe", "region": "EUR"}
      ],
      "profiles": {"semantic": {"enabled": true, "producer_ids": ["p2"]}},
      "achievements": [{
        "canonical_achievement_id": "ach_two",
        "title": "Two",
        "description": "Test",
        "points": 10,
        "supported_modes": ["STANDARD"],
        "minimum_trust_tier": "LOCAL"
      }]
    }"#;
    let pack_b = load_pack_from_zip_bytes(
        &common::build_test_zip(&[("manifest.json", manifest_b.as_bytes(), 0o100644 << 16)]),
        "b.onehundo",
    )
    .unwrap();

    let mut reg = PackRegistry::new();
    reg.insert_pack(pack_a);
    reg.insert_pack(pack_b);

    // Query matches both: sidecar_uuid on pack_a (rank 1) beats rom_hash on pack_b (rank 2)
    let (_, matched) = reg
        .match_pack(&MatchQuery {
            canonical_game_id: None,
            sidecar_uuid: Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into()),
            rom_hash: Some("cafebabe".into()),
            recomp_game_id: None,
            build_id: None,
            asset_archive_hash: None,
            platform_id: None,
            region: Some("EUR".into()),
            ..Default::default()
        })
        .expect("should match pack");
    assert_eq!(matched.pack_id, "test.security.pack");
    assert_eq!(matched.precedence_rank, 1);

    // Wrong region on rom_hash does not match pack_b
    assert!(reg
        .match_pack(&MatchQuery {
            canonical_game_id: None,
            sidecar_uuid: None,
            rom_hash: Some("cafebabe".into()),
            recomp_game_id: None,
            build_id: None,
            asset_archive_hash: None,
            platform_id: None,
            region: Some("JPN".into()),
            ..Default::default()
        })
        .is_none());
}

#[test]
fn launcher_scoped_executable_matchers_need_their_launcher() {
    // Bundled packs plus the unbundled starters (`packs-drafts/`, jak2 and jak3 among them).
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut reg = PackRegistry::new();
    assert!(reg.discover_in_dir(&root.join("packs")) + reg.discover_in_dir(&root.join("packs-drafts")) >= 27);

    // OpenGOAL packs scope their `gk` executable matcher to the `opengoal` launcher.
    for exe in ["pkgkitd", "/usr/libexec/pkgkitd", "gk", "gkrellm"] {
        let hit = reg.match_pack(&MatchQuery {
            executable: Some(exe.to_string()),
            ..Default::default()
        });
        assert!(
            hit.map(|(p, _)| !p.manifest.pack_id.starts_with("opengoal.")).unwrap_or(true),
            "launcher-less executable {exe:?} must not resolve to an OpenGOAL pack"
        );
    }

    let (pack, res) = reg
        .match_pack(&MatchQuery {
            executable: Some("gk".to_string()),
            launcher: Some("opengoal".to_string()),
            ..Default::default()
        })
        .expect("gk under the opengoal launcher resolves");
    assert!(pack.manifest.pack_id.starts_with("opengoal."));
    assert_eq!(res.matched_by, "Executable");

    let none = reg.match_pack(&MatchQuery {
        executable: Some("pkgkitd".to_string()),
        launcher: Some("opengoal".to_string()),
        ..Default::default()
    });
    assert!(none.is_none(), "pkgkitd is not OpenGOAL's gk binary");

    // Matchers with no launcher scope still match launcher-less queries.
    let (lp, _) = reg
        .match_pack(&MatchQuery {
            executable: Some("/opt/longshot/longshot".to_string()),
            ..Default::default()
        })
        .expect("unscoped executable matcher still matches");
    assert_eq!(lp.manifest.pack_id, "nintendo.oot.longshot.pc");
}


#[test]
fn manifest_supports_oap_edition_and_achievement_ids() {
    let manifest = r#"{
      "manifest_version": "0.1.0",
      "pack_id": "test.oap.mapped",
      "canonical_game_id": "test.oap.game",
      "oap_edition_id": "steam-test-oap-edition",
      "title": "Mapped Pack",
      "matchers": [{"matcher_type": "build_id", "value": "mapped-1.0"}],
      "profiles": {"semantic": {"enabled": true, "producer_ids": ["mapped_prod"]}},
      "achievements": [{
        "canonical_achievement_id": "ach_one",
        "oap_achievement_id": "STEAM_ACH_001",
        "title": "One",
        "description": "Test",
        "points": 10,
        "supported_modes": ["STANDARD"],
        "minimum_trust_tier": "LOCAL"
      }]
    }"#;
    let loaded = load_pack_from_zip_bytes(
        &common::build_test_zip(&[("manifest.json", manifest.as_bytes(), 0o100644 << 16)]),
        "mapped.onehundo",
    )
    .expect("manifest with oap_edition_id and oap_achievement_id should validate");
    assert_eq!(loaded.manifest.oap_edition_id.as_deref(), Some("steam-test-oap-edition"));
    assert_eq!(loaded.mapped_oap_edition.as_deref(), Some("steam-test-oap-edition"));
    assert_eq!(
        loaded.manifest.achievements[0].oap_achievement_id.as_deref(),
        Some("STEAM_ACH_001")
    );

    let bad_manifest = manifest.replace("steam-test-oap-edition", "Bad..Edition");
    let err = load_pack_from_zip_bytes(
        &common::build_test_zip(&[("manifest.json", bad_manifest.as_bytes(), 0o100644 << 16)]),
        "bad.onehundo",
    )
    .unwrap_err();
    assert!(err.contains("oap_edition_id"), "unexpected error: {err}");
}
