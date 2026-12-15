//! Ed25519 pack signature verification (`daemon/packs/signature.rs`): trusted, unknown, unsigned,
//! tampered and corrupted packs; keyring config; the protocol's Python-signed conformance fixtures.

mod common;

use ed25519_dalek::{Signer, SigningKey};
use onehundo_client::core::types::sha256_hex;
use onehundo_client::packs::manifest::{load_pack_from_zip_bytes, load_pack_from_zip_bytes_with_keyring, LoadedPack};
use onehundo_client::packs::matcher::PackRegistry;
use onehundo_client::packs::signature::{
    pack_signing_message, PackVerificationStatus, TrustedKey, TrustedKeyring, PACK_SIGNATURE_DOMAIN,
};
use onehundo_client::ui::pack_browser::render_pack_browser_html;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;

const PUBLISHER_SEED: [u8; 32] = [7u8; 32];
const OTHER_SEED: [u8; 32] = [9u8; 32];
const KEY_ID: &str = "test-publisher-1";

fn base_manifest() -> Value {
    json!({
        "manifest_version": "0.1.0",
        "pack_id": "test.signed.pack",
        "pack_version": "1.0.0",
        "canonical_game_id": "test.signed",
        "title": "Signed Test Pack",
        "matchers": [{"matcher_type": "save_path_glob", "value": "**/signed-test/save*.json", "os": "linux"}],
        "profiles": {"observation": {
            "enabled": true,
            "sources": [{"source_type": "save_file", "evidence_class": "LOCALLY_OBSERVED", "file_glob": "**/signed-test/save*.json"}],
            "rules_file": "rules/save.json"
        }},
        "achievements": [{
            "canonical_achievement_id": "first_flag",
            "title": "First Flag",
            "description": "Set the first flag.",
            "points": 10,
            "supported_modes": ["STANDARD"],
            "minimum_trust_tier": "LOCAL"
        }]
    })
}

fn save_rules(expected: bool) -> Vec<u8> {
    serde_json::to_vec_pretty(&json!({
        "schema_version": "0.1.0",
        "canonical_game_id": "test.signed",
        "watchers": [{
            "id": "main_json",
            "source_type": "save_file",
            "format": "json",
            "file_glob": "**/signed-test/save*.json",
            "achievement_rules": [{
                "achievement_id": "first_flag",
                "conditions": [{"path": "flags.first", "value_type": "bool", "op": "==", "value": expected}]
            }]
        }]
    }))
    .unwrap()
}

/// Sign `manifest` (with `rules`) exactly as a publisher would; returns the signed manifest.
fn sign_manifest(mut manifest: Value, rules: &[u8], seed: &[u8; 32], key_id: &str) -> Value {
    let key = SigningKey::from_bytes(seed);
    manifest["signature"] = json!({
        "alg": "ed25519",
        "key_id": key_id,
        "signer_public_key": hex(key.verifying_key().as_bytes()),
        "canonicalization": "rfc8785-jcs",
        "signed_at": "2026-11-29T00:00:00Z"
    });
    let message = pack_signing_message(&manifest, &entries_for(&manifest, rules)).unwrap();
    manifest["signature"]["sig"] = Value::String(hex(&key.sign(&message).to_bytes()));
    manifest
}

fn entries_for(manifest: &Value, rules: &[u8]) -> BTreeMap<String, Vec<u8>> {
    BTreeMap::from([
        ("manifest.json".to_string(), serde_json::to_vec(manifest).unwrap()),
        ("rules/save.json".to_string(), rules.to_vec()),
    ])
}

fn zip_pack(manifest: &Value, rules: &[u8]) -> Vec<u8> {
    let manifest_bytes = serde_json::to_vec_pretty(manifest).unwrap();
    common::build_test_zip(&[
        ("manifest.json", &manifest_bytes, 0o100644 << 16),
        ("rules/save.json", rules, 0o100644 << 16),
    ])
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn keyring_with(seed: &[u8; 32], key_id: &str) -> TrustedKeyring {
    let mut ring = TrustedKeyring::empty();
    ring.add(TrustedKey {
        key_id: key_id.to_string(),
        public_key: SigningKey::from_bytes(seed).verifying_key().to_bytes(),
        publisher: "Test Publisher".to_string(),
    });
    ring
}

fn load(manifest: &Value, rules: &[u8], keyring: &TrustedKeyring) -> LoadedPack {
    load_pack_from_zip_bytes_with_keyring(&zip_pack(manifest, rules), "test.onehundo", keyring)
        .expect("pack loads")
}

#[test]
fn valid_signature_with_trusted_key_is_verified_trusted() {
    let rules = save_rules(true);
    let signed = sign_manifest(base_manifest(), &rules, &PUBLISHER_SEED, KEY_ID);
    let pack = load(&signed, &rules, &keyring_with(&PUBLISHER_SEED, KEY_ID));
    let v = &pack.verification;
    assert_eq!(v.status, PackVerificationStatus::VerifiedTrustedKey, "{:?}", v);
    assert_eq!(v.key_id.as_deref(), Some(KEY_ID));
    assert_eq!(v.publisher.as_deref(), Some("Test Publisher"));
    let pk = SigningKey::from_bytes(&PUBLISHER_SEED).verifying_key().to_bytes();
    assert_eq!(v.fingerprint.as_deref(), Some(sha256_hex(&pk).as_str()));
    assert!(v.detail.is_none());
    assert_eq!(pack.summary().verification, *v);
}

#[test]
fn valid_signature_with_unknown_key_is_verified_unknown() {
    let rules = save_rules(true);
    let signed = sign_manifest(base_manifest(), &rules, &OTHER_SEED, "someone-else");

    // Bundled keyring (no official key yet) and a keyring holding a different key.
    let bundled = load_pack_from_zip_bytes(&zip_pack(&signed, &rules), "x.onehundo").unwrap();
    assert_eq!(bundled.verification.status, PackVerificationStatus::VerifiedUnknownKey);
    let pack = load(&signed, &rules, &keyring_with(&PUBLISHER_SEED, KEY_ID));
    assert_eq!(pack.verification.status, PackVerificationStatus::VerifiedUnknownKey);
    assert_eq!(pack.verification.key_id.as_deref(), Some("someone-else"));
    assert!(pack.verification.publisher.is_none());

    // The right public key under another key_id is not trusted.
    let relabelled = sign_manifest(base_manifest(), &rules, &PUBLISHER_SEED, "not-the-keyring-label");
    let pack = load(&relabelled, &rules, &keyring_with(&PUBLISHER_SEED, KEY_ID));
    assert_eq!(pack.verification.status, PackVerificationStatus::VerifiedUnknownKey);
    assert!(pack.verification.detail.unwrap().contains("different key_id"));
}

#[test]
fn unsigned_pack_is_unsigned_and_loads() {
    let rules = save_rules(true);
    let pack = load(&base_manifest(), &rules, &keyring_with(&PUBLISHER_SEED, KEY_ID));
    assert_eq!(pack.verification.status, PackVerificationStatus::Unsigned);
    assert!(pack.verification.key_id.is_none() && pack.verification.detail.is_none());
    assert_eq!(pack.save_watchers.len(), 1, "unsigned local packs stay usable");
}

#[test]
fn tampered_manifest_field_after_signing_is_invalid() {
    let rules = save_rules(true);
    let ring = keyring_with(&PUBLISHER_SEED, KEY_ID);
    let signed = sign_manifest(base_manifest(), &rules, &PUBLISHER_SEED, KEY_ID);

    let mut points = signed.clone();
    points["achievements"][0]["points"] = json!(100);
    let mut matcher = signed.clone();
    matcher["matchers"][0]["value"] = json!("**/*.json");
    let mut signed_at = signed.clone();
    signed_at["signature"]["signed_at"] = json!("2030-01-01T00:00:00Z");
    let mut key_id = signed.clone();
    key_id["signature"]["key_id"] = json!("other-label");

    for (name, m) in [("points", points), ("matcher", matcher), ("signed_at", signed_at), ("key_id", key_id)] {
        let pack = load(&m, &rules, &ring);
        assert_eq!(pack.verification.status, PackVerificationStatus::InvalidSignature, "{}", name);
        assert!(pack.verification.detail.as_deref().unwrap().contains("does not verify"), "{}", name);
        assert!(!pack.verification.status.is_signature_valid());
    }
}

#[test]
fn tampered_rules_entry_after_signing_is_invalid() {
    let ring = keyring_with(&PUBLISHER_SEED, KEY_ID);
    let signed = sign_manifest(base_manifest(), &save_rules(true), &PUBLISHER_SEED, KEY_ID);
    let pack = load(&signed, &save_rules(false), &ring);
    assert_eq!(pack.verification.status, PackVerificationStatus::InvalidSignature);

    // An added file is also outside the signature.
    let manifest_bytes = serde_json::to_vec(&signed).unwrap();
    let rules = save_rules(true);
    let extra = common::build_test_zip(&[
        ("manifest.json", &manifest_bytes, 0o100644 << 16),
        ("rules/save.json", &rules, 0o100644 << 16),
        ("rules/extra.json", b"{}", 0o100644 << 16),
    ]);
    let pack = load_pack_from_zip_bytes_with_keyring(&extra, "extra.onehundo", &ring).unwrap();
    assert_eq!(pack.verification.status, PackVerificationStatus::InvalidSignature);
}

#[test]
fn corrupted_or_malformed_signature_is_invalid() {
    let rules = save_rules(true);
    let ring = keyring_with(&PUBLISHER_SEED, KEY_ID);
    let signed = sign_manifest(base_manifest(), &rules, &PUBLISHER_SEED, KEY_ID);
    let sig_hex = signed["signature"]["sig"].as_str().unwrap().to_string();

    let mut flipped = signed.clone();
    let mut raw: Vec<u8> = (0..64).map(|i| u8::from_str_radix(&sig_hex[i * 2..i * 2 + 2], 16).unwrap()).collect();
    raw[40] ^= 0x01;
    flipped["signature"]["sig"] = json!(hex(&raw));

    // S + L: same signature mathematically, rejected by strict verification (malleability).
    let mut malleable = signed.clone();
    let mut s = raw.clone();
    s[40] ^= 0x01; // restore
    let l: [u8; 32] = [
        0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0xde, 0x14,
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x10,
    ];
    let mut carry = 0u16;
    for i in 0..32 {
        let sum = s[32 + i] as u16 + l[i] as u16 + carry;
        s[32 + i] = sum as u8;
        carry = sum >> 8;
    }
    malleable["signature"]["sig"] = json!(hex(&s));

    let mut short = signed.clone();
    short["signature"]["sig"] = json!(&sig_hex[..126]);
    let mut upper = signed.clone();
    upper["signature"]["sig"] = json!(sig_hex.to_uppercase());
    let mut bad_key = signed.clone();
    bad_key["signature"]["signer_public_key"] = json!("zz".repeat(32));
    let mut bad_alg = signed.clone();
    bad_alg["signature"]["alg"] = json!("rsa");
    let mut bad_canon = signed.clone();
    bad_canon["signature"]["canonicalization"] = json!("none");

    for (name, m, needle) in [
        ("flipped", flipped, "does not verify"),
        ("malleable", malleable, "does not verify"),
        ("short", short, "sig is not"),
        ("upper", upper, "sig is not"),
        ("bad_key", bad_key, "signer_public_key"),
        ("bad_alg", bad_alg, "alg"),
        ("bad_canon", bad_canon, "canonicalization"),
    ] {
        let pack = load(&m, &rules, &ring);
        assert_eq!(pack.verification.status, PackVerificationStatus::InvalidSignature, "{}", name);
        let detail = pack.verification.detail.clone().unwrap_or_default();
        assert!(detail.contains(needle), "{}: {}", name, detail);
    }
}

#[test]
fn signature_survives_reformatting_and_key_reordering() {
    let rules = save_rules(true);
    let signed = sign_manifest(base_manifest(), &rules, &PUBLISHER_SEED, KEY_ID);
    // Compact, keys in reverse order: same JCS form.
    let obj = signed.as_object().unwrap();
    let reordered: Vec<String> = obj
        .iter()
        .rev()
        .map(|(k, v)| format!("{}:{}", serde_json::to_string(k).unwrap(), serde_json::to_string(v).unwrap()))
        .collect();
    let compact = format!("{{{}}}", reordered.join(","));
    let zip = common::build_test_zip(&[
        ("manifest.json", compact.as_bytes(), 0o100644 << 16),
        ("rules/save.json", &rules, 0o100644 << 16),
    ]);
    let pack = load_pack_from_zip_bytes_with_keyring(&zip, "c.onehundo", &keyring_with(&PUBLISHER_SEED, KEY_ID)).unwrap();
    assert_eq!(pack.verification.status, PackVerificationStatus::VerifiedTrustedKey);
}

#[test]
fn signing_message_is_domain_separated_jcs() {
    let rules = save_rules(true);
    let signed = sign_manifest(base_manifest(), &rules, &PUBLISHER_SEED, KEY_ID);
    let message = pack_signing_message(&signed, &entries_for(&signed, &rules)).unwrap();
    assert!(message.starts_with(PACK_SIGNATURE_DOMAIN));
    let body = std::str::from_utf8(&message[PACK_SIGNATURE_DOMAIN.len()..]).unwrap();
    let expected_entries = format!("{{\"entries\":{{\"rules/save.json\":\"{}\"}},\"manifest\":{{", sha256_hex(&rules));
    assert!(body.starts_with(&expected_entries), "{}", body);
    assert!(!body.contains("\"sig\":"), "sig must not be signed");
    let pk = hex(SigningKey::from_bytes(&PUBLISHER_SEED).verifying_key().as_bytes());
    let expected_tail = format!(
        "\"signature\":{{\"alg\":\"ed25519\",\"canonicalization\":\"rfc8785-jcs\",\"key_id\":\"{}\",\"signed_at\":\"2026-11-29T00:00:00Z\",\"signer_public_key\":\"{}\"}}}}",
        KEY_ID, pk
    );
    assert!(body.ends_with(&expected_tail), "{}", body);
}

#[test]
fn legacy_signature_shape_and_duplicate_entries_are_rejected() {
    let rules = save_rules(true);
    let mut legacy = base_manifest();
    legacy["signature"] = json!({"algorithm": "ed25519", "key_id": "k", "signature_base64": "AAAA", "signed_at": "2026-01-01T00:00:00Z"});
    let err = load_pack_from_zip_bytes(&zip_pack(&legacy, &rules), "legacy.onehundo").unwrap_err();
    assert!(err.contains("schema parse error"), "{}", err);

    let manifest_bytes = serde_json::to_vec(&base_manifest()).unwrap();
    let dup = common::build_test_zip(&[
        ("manifest.json", &manifest_bytes, 0o100644 << 16),
        ("rules/save.json", &rules, 0o100644 << 16),
        ("rules/save.json", b"{}", 0o100644 << 16),
    ]);
    let err = load_pack_from_zip_bytes(&dup, "dup.onehundo").unwrap_err();
    assert!(err.contains("duplicate"), "{}", err);
}

#[test]
fn registry_reads_keyring_from_config_dir_and_reports_bad_keyring() {
    let dir = common::temp_test_dir("pack_sig_registry");
    let config_dir = dir.join("config");
    let packs_dir = dir.join("packs");
    fs::create_dir_all(&config_dir).unwrap();
    fs::create_dir_all(&packs_dir).unwrap();

    let rules = save_rules(true);
    let signed = sign_manifest(base_manifest(), &rules, &PUBLISHER_SEED, KEY_ID);
    fs::write(packs_dir.join("signed.onehundo"), zip_pack(&signed, &rules)).unwrap();
    let pk = hex(SigningKey::from_bytes(&PUBLISHER_SEED).verifying_key().as_bytes());
    let keyring = json!({"keyring_version": "0.1.0", "keys": [{"key_id": KEY_ID, "public_key": pk, "publisher": "Test Publisher"}]});
    fs::write(config_dir.join("trusted-keys.json"), serde_json::to_vec(&keyring).unwrap()).unwrap();

    let mut reg = PackRegistry::for_config(&config_dir, None);
    assert_eq!(reg.keyring().len(), 3, "the config key overlays the two bundled pack keys");
    assert_eq!(reg.discover_in_dir(&packs_dir), 1);
    assert!(reg.load_errors().is_empty(), "{:?}", reg.load_errors());
    let summaries = reg.summaries();
    assert_eq!(summaries[0].verification.status, PackVerificationStatus::VerifiedTrustedKey);
    let wire = serde_json::to_value(&summaries[0]).unwrap();
    assert_eq!(wire["verification"]["status"], "VERIFIED_TRUSTED_KEY");
    assert_eq!(wire["verification"]["key_id"], KEY_ID);

    // Explicit keyring path wins over the config-dir default.
    let mut reg = PackRegistry::for_config(&config_dir, Some(&dir.join("missing.json")));
    reg.discover_in_dir(&packs_dir);
    assert_eq!(reg.summaries()[0].verification.status, PackVerificationStatus::VerifiedUnknownKey);

    // A malformed keyring keeps the bundled one and is reported.
    fs::write(config_dir.join("trusted-keys.json"), b"{\"keyring_version\":\"0.1.0\",\"keys\":[{\"key_id\":\"x\"}]}").unwrap();
    let mut reg = PackRegistry::for_config(&config_dir, None);
    assert_eq!(reg.load_errors().len(), 1);
    assert!(reg.load_errors()[0].0.ends_with("trusted-keys.json"));
    reg.discover_in_dir(&packs_dir);
    assert_eq!(reg.summaries()[0].verification.status, PackVerificationStatus::VerifiedUnknownKey);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn pack_browser_flags_invalid_signatures() {
    let rules = save_rules(true);
    let mut tampered = sign_manifest(base_manifest(), &rules, &PUBLISHER_SEED, KEY_ID);
    tampered["title"] = json!("Signed Test Pack (edited)");
    let pack = load(&tampered, &rules, &TrustedKeyring::empty());
    let html = render_pack_browser_html(&[&pack], &[]);
    assert!(html.contains("Invalid signature"), "pack browser must flag invalid signatures");
    assert!(!html.contains("Signed, trusted key"));
}

#[test]
fn protocol_signed_fixtures_match_expected_outcomes() {
    let dir = common::protocol_root().join("conformance/fixtures/packs/signed");
    let expected: Value = serde_json::from_str(&fs::read_to_string(dir.join("expected.json")).expect("expected.json")).unwrap();
    let keyring = TrustedKeyring::from_file(&dir.join(expected["keyring"].as_str().unwrap())).unwrap();
    let fixtures = expected["fixtures"].as_object().unwrap();
    assert!(fixtures.len() >= 5);
    for (name, want) in fixtures {
        let bytes = fs::read(dir.join(name)).unwrap();
        for (ring, field) in [(&keyring, "with_keyring"), (&TrustedKeyring::empty(), "without_keyring")] {
            let pack = load_pack_from_zip_bytes_with_keyring(&bytes, name, ring)
                .unwrap_or_else(|e| panic!("{} should load: {}", name, e));
            assert_eq!(pack.verification.status.as_str(), want[field].as_str().unwrap(), "{} {}", name, field);
        }
    }
}

#[test]
fn the_official_key_id_means_nothing_without_the_official_key() {
    let rules = save_rules(true);
    let posing = sign_manifest(base_manifest(), &rules, &OTHER_SEED, "onehundo-official-2026-12");
    let pack = load_pack_from_zip_bytes(&zip_pack(&posing, &rules), "x.onehundo").unwrap();
    assert_eq!(pack.verification.status, PackVerificationStatus::VerifiedUnknownKey);

    // The official public key pasted over a signature made with another key doesn't verify at all.
    let mut pasted = posing;
    pasted["signature"]["signer_public_key"] =
        json!("288fd3d65ddc9b330039bd6cfe4df34f06aa742896f328a4b19d072738410e2a");
    let pack = load_pack_from_zip_bytes(&zip_pack(&pasted, &rules), "x.onehundo").unwrap();
    assert_eq!(pack.verification.status, PackVerificationStatus::InvalidSignature);
}
