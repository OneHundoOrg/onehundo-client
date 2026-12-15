//! Ed25519 signatures of app releases (platform decision 0054).
//!
//! ```text
//! message = "onehundo:release:v1" || 0x00 || JCS({ "filename", "sha256", "size_bytes", "version" })
//! ```
//!
//! Releases have their own keyring (`release-keys.json`) and their own prefix: the pack publisher
//! key signs packs only (protocol ADR-004), so neither a pack key nor a pack signature ever stands
//! in for a release's. With no release key in the keyring nothing can be verified and updates rest
//! on HTTPS and the checksum; with one, an update that isn't signed by it is refused.

use crate::packs::signature::{canonicalize_jcs, decode_lower_hex, TrustedKeyring};
use crate::ui::desktop::updater::Release;
use ed25519_dalek::{Signature, VerifyingKey};

pub const RELEASE_SIGNATURE_DOMAIN: &[u8] = b"onehundo:release:v1\0";
/// The only file an update may be. Signed, so another signed file can't be offered as this one.
pub const RELEASE_FILENAME: &str = "OneHundo-x86_64.AppImage";
const BUNDLED_RELEASE_KEYS: &str = include_str!("release-keys.json");

pub fn bundled_release_keys() -> TrustedKeyring {
    TrustedKeyring::from_json_str(BUNDLED_RELEASE_KEYS).expect("bundled release-keys.json is valid")
}

pub fn release_message(release: &Release) -> Vec<u8> {
    let body = serde_json::json!({
        "filename": release.filename,
        "sha256": release.sha256,
        "size_bytes": release.size_bytes,
        "version": release.version,
    });
    let mut message = RELEASE_SIGNATURE_DOMAIN.to_vec();
    message.extend(canonicalize_jcs(&body).unwrap_or_default().into_bytes());
    message
}

pub fn verify_release(release: &Release, keys: &TrustedKeyring) -> Result<(), String> {
    if keys.is_empty() {
        return Ok(());
    }
    let refuse = |why: &str| Err(format!("The update was refused: {}. Nothing was changed.", why));
    let (Some(key_id), Some(signature)) = (&release.key_id, &release.signature) else {
        return refuse("it is not signed");
    };
    if release.filename != RELEASE_FILENAME {
        return refuse("it is not the file this app updates from");
    }
    let Some(signature) = decode_lower_hex::<64>(signature) else {
        return refuse("its signature could not be read");
    };
    let mut known = keys.keys().iter().filter(|k| &k.key_id == key_id).peekable();
    if known.peek().is_none() {
        return refuse("it is signed with an unknown key");
    }
    let (message, signature) = (release_message(release), Signature::from_bytes(&signature));
    let verified = known.any(|k| {
        VerifyingKey::from_bytes(&k.public_key)
            .is_ok_and(|key| key.verify_strict(&message, &signature).is_ok())
    });
    if verified {
        Ok(())
    } else {
        refuse("its signature is wrong")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Made by `scripts/sign_release.py` with a throwaway key that was never stored: the tool and
    /// this verifier agree byte for byte.
    const TOOL_KEYS: &str = r#"{"keyring_version": "0.1.0", "keys": [{"key_id": "tool-vector", "public_key": "68ed822f2a1fcb351587559903c37351460b2d284296b93f7ef3dcd4a1aa1734", "publisher": "Throwaway"}]}"#;
    const TOOL_RELEASE: &str = r#"{"version": "0.2.0", "filename": "OneHundo-x86_64.AppImage", "size_bytes": 19, "sha256": "e13dda4c3c209b044a41b6151b49ad7092c980d9a1bc8fee8b855eeb9c906cd1", "key_id": "tool-vector", "signature": "01b20076157ae8427c2f2e66e9b70ef0d03d60bfbe9902a70960a8be1b3fa500a9b0838b7288ef593afdb14929c0dcb9cc9b0c779b89f6e52d635e65b0a9c70d", "url": "https://onehundo.org/OneHundo-x86_64.AppImage"}"#;

    #[test]
    fn a_signature_from_the_signing_tool_verifies_and_covers_every_field() {
        let keys = TrustedKeyring::from_json_str(TOOL_KEYS).unwrap();
        let good: Release = serde_json::from_str(TOOL_RELEASE).unwrap();
        assert_eq!(verify_release(&good, &keys), Ok(()));
        let changes: [fn(&mut Release); 5] = [
            |r| r.version = "0.2.1".to_string(),
            |r| r.size_bytes += 1,
            |r| r.sha256 = "b".repeat(64),
            |r| r.filename = "OneHundo-aarch64.AppImage".to_string(),
            |r| r.key_id = Some("someone-else".to_string()),
        ];
        for (i, change) in changes.into_iter().enumerate() {
            let mut bad = good.clone();
            change(&mut bad);
            assert!(verify_release(&bad, &keys).is_err(), "change {i}");
        }
    }

    #[test]
    fn release_keys_and_pack_keys_are_never_the_same() {
        let packs = TrustedKeyring::bundled();
        assert_eq!(packs.len(), 2); // retired onehundo-official-2026-12 + onehundo-pack-2026-12b (ADR-004)
        let releases = bundled_release_keys();
        let [release] = releases.keys() else { panic!("one release key") };
        assert_eq!(release.key_id, "onehundo-release-2026-12");
        assert!(!VerifyingKey::from_bytes(&release.public_key).unwrap().is_weak());
        for key in releases.keys() {
            assert!(packs.keys().iter().all(|p| p.public_key != key.public_key && p.key_id != key.key_id));
        }
    }
}
