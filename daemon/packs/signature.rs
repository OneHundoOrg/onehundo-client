//! Ed25519 pack signature verification (`onehundo-protocol` `instructions/packs-and-achievements.md` §4).
//!
//! ```text
//! message        = "onehundo:pack:v1" || 0x00 || JCS(signing_object)        (RFC 8785)
//! signing_object = { "entries":   { <archive path>: <sha256 hex>, ... },    // every file but manifest.json
//!                    "manifest":  <manifest.json without "signature">,
//!                    "signature": <signature object without "sig"> }
//! ```
//!
//! Verification uses `ed25519-dalek` `verify_strict`. The resulting [`PackVerification`] is
//! orthogonal to `trust_tier`, `evidence_class` and `verification_state`: it never changes how
//! events from a pack are classified, and unsigned packs stay loadable as `LOCAL`.

use crate::core::types::sha256_hex;
use ed25519_dalek::{Signature, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::sync::OnceLock;

/// Domain-separation prefix for pack signatures.
pub const PACK_SIGNATURE_DOMAIN: &[u8] = b"onehundo:pack:v1\0";
/// File name of a user keyring in the config directory.
pub const TRUSTED_KEYS_FILE: &str = "trusted-keys.json";
/// Keyring compiled into the daemon: the official OneHundo pack publisher key (protocol ADR-004).
const BUNDLED_TRUSTED_KEYS: &str = include_str!("trusted-keys.json");
const MAX_KEYRING_KEYS: usize = 256;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PackVerificationStatus {
    /// Valid signature; `signer_public_key` and `key_id` match a keyring entry.
    VerifiedTrustedKey,
    /// Valid signature from a key that isn't in the keyring (integrity only).
    VerifiedUnknownKey,
    /// No `signature` object (local and draft packs).
    #[default]
    Unsigned,
    /// A `signature` object is present but doesn't verify. Never treated as signed.
    InvalidSignature,
}

impl PackVerificationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::VerifiedTrustedKey => "VERIFIED_TRUSTED_KEY",
            Self::VerifiedUnknownKey => "VERIFIED_UNKNOWN_KEY",
            Self::Unsigned => "UNSIGNED",
            Self::InvalidSignature => "INVALID_SIGNATURE",
        }
    }

    /// Sentence-case label for Game Health and the pack browser.
    pub fn label(self) -> &'static str {
        match self {
            Self::VerifiedTrustedKey => "Signed, trusted key",
            Self::VerifiedUnknownKey => "Signed, unknown key",
            Self::Unsigned => "Unsigned",
            Self::InvalidSignature => "Invalid signature",
        }
    }

    pub fn is_signature_valid(self) -> bool {
        matches!(self, Self::VerifiedTrustedKey | Self::VerifiedUnknownKey)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackVerification {
    pub status: PackVerificationStatus,
    /// `signature.key_id` as written in the manifest, when present.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_id: Option<String>,
    /// Lowercase hex SHA-256 of the 32 raw public-key bytes, when the key decodes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    /// Keyring publisher name (`VerifiedTrustedKey` only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publisher: Option<String>,
    /// Why a signature is invalid or a valid one isn't trusted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl PackVerification {
    pub fn unsigned() -> Self {
        Self::default()
    }

    /// One-line description for diagnostics, e.g. "Signed, unknown key · community-2027".
    pub fn display_line(&self) -> String {
        let label = self.status.label();
        let key = self.key_id.as_deref().unwrap_or("no key_id");
        match self.status {
            PackVerificationStatus::VerifiedTrustedKey => match &self.publisher {
                Some(publisher) => format!("{} · {} ({})", label, publisher, key),
                None => format!("{} · {}", label, key),
            },
            PackVerificationStatus::VerifiedUnknownKey => format!("{} · {}", label, key),
            PackVerificationStatus::Unsigned => label.to_string(),
            PackVerificationStatus::InvalidSignature => match &self.detail {
                Some(detail) => format!("{} · {}", label, detail),
                None => label.to_string(),
            },
        }
    }

    fn invalid(key_id: Option<String>, fingerprint: Option<String>, detail: impl Into<String>) -> Self {
        Self {
            status: PackVerificationStatus::InvalidSignature,
            key_id,
            fingerprint,
            publisher: None,
            detail: Some(detail.into()),
        }
    }
}

// ------------------------------------------------------------------ keyring

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrustedKey {
    pub key_id: String,
    pub public_key: [u8; 32],
    pub publisher: String,
}

/// Trusted publisher keys (`onehundo-protocol` `schemas/pack/trusted-keys.schema.json`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrustedKeyring {
    keys: Vec<TrustedKey>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyringFile {
    keyring_version: String,
    keys: Vec<KeyringEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct KeyringEntry {
    key_id: String,
    public_key: String,
    publisher: String,
    #[serde(default)]
    #[allow(dead_code)]
    note: Option<String>,
}

impl TrustedKeyring {
    pub fn empty() -> Self {
        Self::default()
    }

    /// The keyring compiled into this build.
    pub fn bundled() -> Self {
        static BUNDLED: OnceLock<TrustedKeyring> = OnceLock::new();
        BUNDLED
            .get_or_init(|| {
                TrustedKeyring::from_json_str(BUNDLED_TRUSTED_KEYS)
                    .expect("bundled trusted-keys.json is valid")
            })
            .clone()
    }

    pub fn from_json_str(json: &str) -> Result<Self, String> {
        let file: KeyringFile =
            serde_json::from_str(json).map_err(|e| format!("keyring parse error: {}", e))?;
        if file.keyring_version != "0.1.0" {
            return Err(format!("unsupported keyring_version '{}'", file.keyring_version));
        }
        if file.keys.len() > MAX_KEYRING_KEYS {
            return Err(format!("keyring has more than {} keys", MAX_KEYRING_KEYS));
        }
        let mut ring = Self::empty();
        for (idx, entry) in file.keys.into_iter().enumerate() {
            if !is_valid_key_id(&entry.key_id) {
                return Err(format!("keys[{}].key_id '{}' invalid", idx, entry.key_id));
            }
            if entry.publisher.trim().is_empty() || entry.publisher.len() > 128 {
                return Err(format!("keys[{}].publisher must be 1..=128 chars", idx));
            }
            let public_key = decode_lower_hex::<32>(&entry.public_key)
                .ok_or_else(|| format!("keys[{}].public_key must be 64 lowercase hex chars", idx))?;
            VerifyingKey::from_bytes(&public_key)
                .map_err(|_| format!("keys[{}].public_key is not a valid Ed25519 point", idx))?;
            ring.add(TrustedKey {
                key_id: entry.key_id,
                public_key,
                publisher: entry.publisher,
            });
        }
        Ok(ring)
    }

    pub fn from_file(path: &Path) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path)
            .map_err(|e| format!("failed to read '{}': {}", path.display(), e))?;
        Self::from_json_str(&raw).map_err(|e| format!("{}: {}", path.display(), e))
    }

    /// Bundled keys plus the keys in `path` when that file exists. A missing file is not an
    /// error; a malformed one is reported and leaves the bundled keyring in place.
    pub fn bundled_with_overlay(path: &Path) -> (Self, Option<String>) {
        let mut ring = Self::bundled();
        if !path.exists() {
            return (ring, None);
        }
        match Self::from_file(path) {
            Ok(extra) => {
                ring.extend(extra);
                (ring, None)
            }
            Err(e) => (ring, Some(e)),
        }
    }

    pub fn add(&mut self, key: TrustedKey) {
        if !self.keys.contains(&key) {
            self.keys.push(key);
        }
    }

    pub fn extend(&mut self, other: TrustedKeyring) {
        for key in other.keys {
            self.add(key);
        }
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn keys(&self) -> &[TrustedKey] {
        &self.keys
    }

    fn find(&self, public_key: &[u8; 32], key_id: &str) -> Option<&TrustedKey> {
        self.keys
            .iter()
            .find(|k| &k.public_key == public_key && k.key_id == key_id)
    }

    fn has_public_key(&self, public_key: &[u8; 32]) -> bool {
        self.keys.iter().any(|k| &k.public_key == public_key)
    }
}

fn is_valid_key_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && s.as_bytes()[0].is_ascii_alphanumeric()
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b':' | b'-'))
}

pub(crate) fn decode_lower_hex<const N: usize>(s: &str) -> Option<[u8; N]> {
    let b = s.as_bytes();
    if b.len() != N * 2 {
        return None;
    }
    fn nibble(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            _ => None,
        }
    }
    let mut out = [0u8; N];
    for (i, pair) in b.as_chunks::<2>().0.iter().enumerate() {
        out[i] = (nibble(pair[0])? << 4) | nibble(pair[1])?;
    }
    Some(out)
}

// ------------------------------------------------------------------ RFC 8785 (JCS)

/// Serialize a parsed JSON value per RFC 8785 (JSON Canonicalization Scheme).
pub fn canonicalize_jcs(value: &Value) -> Result<String, String> {
    let mut out = String::new();
    write_jcs(value, &mut out)?;
    Ok(out)
}

fn write_jcs(value: &Value, out: &mut String) -> Result<(), String> {
    match value {
        Value::Null => out.push_str("null"),
        Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        Value::Number(n) => out.push_str(&jcs_number(n)?),
        Value::String(s) => write_jcs_string(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_jcs(item, out)?;
            }
            out.push(']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_by(|a, b| a.encode_utf16().cmp(b.encode_utf16()));
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_jcs_string(key, out);
                out.push(':');
                write_jcs(&map[key], out)?;
            }
            out.push('}');
        }
    }
    Ok(())
}

fn write_jcs_string(s: &str, out: &mut String) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\u{0C}' => out.push_str("\\f"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

const MAX_SAFE_INTEGER: u64 = 1 << 53;

fn jcs_number(n: &serde_json::Number) -> Result<String, String> {
    if let Some(i) = n.as_i64() {
        if i.unsigned_abs() <= MAX_SAFE_INTEGER {
            return Ok(i.to_string());
        }
    } else if let Some(u) = n.as_u64() {
        if u <= MAX_SAFE_INTEGER {
            return Ok(u.to_string());
        }
    }
    let f = n
        .as_f64()
        .ok_or_else(|| "number is not representable as an IEEE 754 double".to_string())?;
    format_ecmascript_number(f)
}

/// ECMAScript `Number.prototype.toString()` for a finite double (RFC 8785 §3.2.2.3).
pub fn format_ecmascript_number(f: f64) -> Result<String, String> {
    if !f.is_finite() {
        return Err("NaN and Infinity are not valid JSON numbers".into());
    }
    if f == 0.0 {
        return Ok("0".into());
    }
    // `{:e}` prints the shortest round-trip digits, e.g. "1.2345e-7".
    let sci = format!("{:e}", f.abs());
    let (mantissa, exp) = sci
        .split_once('e')
        .ok_or_else(|| format!("unexpected float format '{}'", sci))?;
    let exp: i32 = exp
        .parse()
        .map_err(|_| format!("unexpected float exponent '{}'", sci))?;
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    let digits = digits.trim_end_matches('0');
    let k = digits.len() as i32;
    let n = exp + 1;
    let mut out = String::new();
    if f < 0.0 {
        out.push('-');
    }
    if k <= n && n <= 21 {
        out.push_str(digits);
        out.extend(std::iter::repeat_n('0', (n - k) as usize));
    } else if 0 < n && n <= 21 {
        out.push_str(&digits[..n as usize]);
        out.push('.');
        out.push_str(&digits[n as usize..]);
    } else if -6 < n && n <= 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-n) as usize));
        out.push_str(digits);
    } else {
        let e = n - 1;
        out.push_str(&digits[..1]);
        if k > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let _ = write!(out, "e{}{}", if e >= 0 { '+' } else { '-' }, e.abs());
    }
    Ok(out)
}

// ------------------------------------------------------------------ signing input + verify

/// The exact bytes a publisher signs. `manifest` must contain a `signature` object.
pub fn pack_signing_message(
    manifest: &Value,
    entries: &BTreeMap<String, Vec<u8>>,
) -> Result<Vec<u8>, String> {
    let obj = manifest
        .as_object()
        .ok_or_else(|| "manifest.json must be a JSON object".to_string())?;
    let sig = obj
        .get("signature")
        .and_then(Value::as_object)
        .ok_or_else(|| "manifest has no signature object".to_string())?;

    let mut body = obj.clone();
    body.remove("signature");
    let mut sig_meta = sig.clone();
    sig_meta.remove("sig");
    let digests: serde_json::Map<String, Value> = entries
        .iter()
        .filter(|(name, _)| name.as_str() != "manifest.json")
        .map(|(name, data)| (name.clone(), Value::String(sha256_hex(data))))
        .collect();

    let mut signing_object = serde_json::Map::new();
    signing_object.insert("entries".into(), Value::Object(digests));
    signing_object.insert("manifest".into(), Value::Object(body));
    signing_object.insert("signature".into(), Value::Object(sig_meta));

    let canonical = canonicalize_jcs(&Value::Object(signing_object))?;
    let mut message = Vec::with_capacity(PACK_SIGNATURE_DOMAIN.len() + canonical.len());
    message.extend_from_slice(PACK_SIGNATURE_DOMAIN);
    message.extend_from_slice(canonical.as_bytes());
    Ok(message)
}

/// Classify a pack's signature. `manifest_json` is the raw `manifest.json`; `entries` are all
/// archive files (including `manifest.json`, which is skipped in the digest list).
pub fn verify_pack_signature(
    manifest_json: &str,
    entries: &BTreeMap<String, Vec<u8>>,
    keyring: &TrustedKeyring,
) -> PackVerification {
    let manifest: Value = match serde_json::from_str(manifest_json) {
        Ok(v) => v,
        Err(e) => return PackVerification::invalid(None, None, format!("manifest parse error: {}", e)),
    };
    let Some(sig) = manifest.get("signature") else {
        return PackVerification::unsigned();
    };
    let Some(sig) = sig.as_object() else {
        return PackVerification::invalid(None, None, "signature is not an object");
    };
    let field = |name: &str| sig.get(name).and_then(Value::as_str);
    let key_id = field("key_id").map(str::to_string);

    let Some(public_key) = field("signer_public_key").and_then(decode_lower_hex::<32>) else {
        return PackVerification::invalid(key_id, None, "signer_public_key is not 64 lowercase hex chars");
    };
    let fingerprint = Some(sha256_hex(&public_key));
    let invalid = |detail: &str| PackVerification::invalid(key_id.clone(), fingerprint.clone(), detail);

    if field("alg") != Some("ed25519") {
        return invalid("unsupported signature alg (expected ed25519)");
    }
    if field("canonicalization") != Some("rfc8785-jcs") {
        return invalid("unsupported canonicalization (expected rfc8785-jcs)");
    }
    let Some(id) = key_id.as_deref().filter(|id| is_valid_key_id(id)) else {
        return invalid("key_id missing or invalid");
    };
    let Some(sig_bytes) = field("sig").and_then(decode_lower_hex::<64>) else {
        return invalid("sig is not 128 lowercase hex chars");
    };
    let Ok(verifying_key) = VerifyingKey::from_bytes(&public_key) else {
        return invalid("signer_public_key is not a valid Ed25519 point");
    };
    let message = match pack_signing_message(&manifest, entries) {
        Ok(m) => m,
        Err(e) => return invalid(&format!("canonicalization failed: {}", e)),
    };
    let signature = Signature::from_bytes(&sig_bytes);
    if verifying_key.verify_strict(&message, &signature).is_err() {
        return invalid("Ed25519 signature does not verify (pack modified after signing, or wrong key)");
    }

    match keyring.find(&public_key, id) {
        Some(trusted) => PackVerification {
            status: PackVerificationStatus::VerifiedTrustedKey,
            key_id,
            fingerprint,
            publisher: Some(trusted.publisher.clone()),
            detail: None,
        },
        None => PackVerification {
            status: PackVerificationStatus::VerifiedUnknownKey,
            detail: Some(if keyring.has_public_key(&public_key) {
                "public key is in the keyring under a different key_id".into()
            } else {
                "signer key is not in the trusted keyring".into()
            }),
            key_id,
            fingerprint,
            publisher: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jcs_sorts_by_utf16_and_escapes_minimally() {
        // By code point U+FB33 < U+1F600; by UTF-16 code unit (JCS) 0xD83D < 0xFB33, so the emoji comes first.
        let v: Value = serde_json::from_str(
            r#"{"b":[1,"\u20ac",null,true],"a":{"\u00e9":1,"\ud83d\ude00":2,"\ufb33":3},"c":"q\"\\\n\u0001\u007f"}"#,
        )
        .unwrap();
        assert_eq!(
            canonicalize_jcs(&v).unwrap(),
            "{\"a\":{\"\u{e9}\":1,\"\u{1f600}\":2,\"\u{fb33}\":3},\"b\":[1,\"\u{20ac}\",null,true],\"c\":\"q\\\"\\\\\\n\\u0001\u{7f}\"}"
        );
    }

    #[test]
    fn jcs_numbers_match_rfc8785_appendix_b() {
        let cases: &[(u64, &str)] = &[
            (0x0000000000000000, "0"),
            (0x8000000000000000, "0"),
            (0x0000000000000001, "5e-324"),
            (0x8000000000000001, "-5e-324"),
            (0x7fefffffffffffff, "1.7976931348623157e+308"),
            (0x4340000000000000, "9007199254740992"),
            (0xc340000000000000, "-9007199254740992"),
            (0x4430000000000000, "295147905179352830000"),
            (0x44b52d02c7e14af5, "9.999999999999997e+22"),
            (0x44b52d02c7e14af6, "1e+23"),
            (0x444b1ae4d6e2ef4f, "999999999999999900000"),
            (0x444b1ae4d6e2ef50, "1e+21"),
            (0x3eb0c6f7a0b5ed8c, "9.999999999999997e-7"),
            (0x3eb0c6f7a0b5ed8d, "0.000001"),
            (0x41b3de4355555553, "333333333.3333332"),
            (0x41b3de4355555557, "333333333.33333343"),
            (0xbfefffffffffffff, "-0.9999999999999999"),
        ];
        for (bits, want) in cases {
            assert_eq!(format_ecmascript_number(f64::from_bits(*bits)).unwrap(), *want, "{:#x}", bits);
        }
        assert!(format_ecmascript_number(f64::NAN).is_err());
        let ints: Value = serde_json::from_str("[0, -1, 9007199254740992, 18446744073709551615]").unwrap();
        assert_eq!(canonicalize_jcs(&ints).unwrap(), "[0,-1,9007199254740992,18446744073709552000]");
    }

    #[test]
    fn rfc8032_test_vector_verifies_strictly() {
        let pk = decode_lower_hex::<32>("d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a").unwrap();
        let sig = decode_lower_hex::<64>(
            "e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b",
        )
        .unwrap();
        let key = VerifyingKey::from_bytes(&pk).unwrap();
        assert!(key.verify_strict(b"", &Signature::from_bytes(&sig)).is_ok());
        assert!(key.verify_strict(b"x", &Signature::from_bytes(&sig)).is_err());
    }

    #[test]
    fn keyring_rejects_malformed_entries_and_bundled_parses() {
        let bundled = TrustedKeyring::bundled();
        // ADR-004 rotation 2026-12-15: the retired key stays to verify earlier packs.
        let [retired, current] = bundled.keys() else { panic!("retired + current pack keys") };
        assert_eq!(retired.key_id, "onehundo-official-2026-12");
        assert_eq!(
            retired.public_key,
            decode_lower_hex::<32>("288fd3d65ddc9b330039bd6cfe4df34f06aa742896f328a4b19d072738410e2a").unwrap()
        );
        assert_eq!(current.key_id, "onehundo-pack-2026-12b");
        assert_eq!(
            current.public_key,
            decode_lower_hex::<32>("82787c84951f5fd09528aaac75c3dec0daff1525ee2d503633cfd99473491f4f").unwrap()
        );
        for k in [retired, current] {
            assert!(!VerifyingKey::from_bytes(&k.public_key).unwrap().is_weak());
        }
        for bad in [
            r#"{"keyring_version":"9","keys":[]}"#,
            r#"{"keyring_version":"0.1.0","keys":[{"key_id":"k","public_key":"zz","publisher":"p"}]}"#,
            r#"{"keyring_version":"0.1.0","keys":[{"key_id":"-k","public_key":"d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a","publisher":"p"}]}"#,
            r#"{"keyring_version":"0.1.0","keys":[],"extra":1}"#,
        ] {
            assert!(TrustedKeyring::from_json_str(bad).is_err(), "{}", bad);
        }
    }
}
