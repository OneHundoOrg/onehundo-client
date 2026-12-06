//! Packs from the platform's public index (`GET /v1/packs/index`, protocol decision 0006), so a
//! new or edited pack reaches players without a client release. A pack installs only when it
//! verifies as `VERIFIED_TRUSTED_KEY` under the bundled keyring, and with the same rule as a
//! bundled pack (`bundled.rs`): never over a newer pack, the replaced file kept as `.bak`.

use super::bundled::write_pack;
use super::manifest::load_pack_from_zip_bytes;
use super::matcher::{is_trusted, pack_version, parse_version, supersedes, PackRegistry};
use super::signature::PackVerificationStatus;
use crate::core::types::{is_valid_canonical_id, sha256_hex};
use serde::Deserialize;
use std::collections::HashSet;
use std::path::Path;

/// One `PackResolveResponse` item of the index.
#[derive(Debug, Clone, Deserialize)]
pub struct PackIndexEntry {
    pub canonical_game_id: String,
    pub pack_id: String,
    pub pack_version: String,
    pub download_url: String,
    pub pack_sha256: String,
    /// A hint only: trust comes from verifying the archive.
    #[serde(default)]
    pub signature_key_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PackIndex {
    pub packs: Vec<PackIndexEntry>,
}

#[derive(Debug, Default)]
pub struct PackUpdateSummary {
    /// `<pack_id> <pack_version>` of each pack written to the data directory.
    pub installed: Vec<String>,
    /// `(pack_id, reason)` for each entry that was refused or could not be fetched.
    pub refused: Vec<(String, String)>,
}

/// `(scheme, authority)` of an absolute `http(s)` URL, lowercased; `None` with user info.
fn origin(url: &str) -> Option<(String, String)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?.to_ascii_lowercase();
    let scheme = scheme.to_ascii_lowercase();
    if authority.is_empty() || authority.contains('@') || !(scheme == "https" || scheme == "http") {
        return None;
    }
    Some((scheme, authority))
}

fn is_loopback(authority: &str) -> bool {
    let host = authority.rsplit_once(':').map_or(authority, |(h, _)| h);
    host == "127.0.0.1" || host == "localhost"
}

/// An index entry may be fetched only from the platform's own host or its `cdn.` subdomain over
/// `https`; a loopback `http` platform (tests) may serve its own origin.
pub fn download_url_allowed(platform_url: &str, download_url: &str) -> bool {
    let (Some((ps, pa)), Some((ds, da))) = (origin(platform_url), origin(download_url)) else {
        return false;
    };
    if ps == "https" {
        ds == "https" && (da == pa || da == format!("cdn.{}", pa))
    } else {
        ds == ps && da == pa && is_loopback(&pa)
    }
}

/// Installs every index entry that is newer than (or as new as and more trusted than) the pack
/// held in `data_packs` and passes every check. `fetch` returns an archive's bytes. An archive that
/// fails a check is remembered in `failed` by its SHA-256, so it is not fetched again this run; a
/// fetch error is not (it may pass next time).
pub fn install_from_index(
    index: &PackIndex,
    platform_url: &str,
    data_packs: &Path,
    failed: &mut HashSet<String>,
    fetch: &dyn Fn(&str) -> Result<Vec<u8>, String>,
) -> PackUpdateSummary {
    let mut summary = PackUpdateSummary::default();
    let mut held_packs = PackRegistry::new();
    held_packs.discover_in_dir(data_packs);
    for entry in &index.packs {
        if failed.contains(&entry.pack_sha256) {
            continue;
        }
        let held = held_packs.get(&entry.pack_id);
        if held.is_some_and(|h| h.pack_sha256 == entry.pack_sha256) {
            continue;
        }
        let wanted_version = parse_version(&entry.pack_version);
        // Skip without fetching what cannot win: a trusted pack at least as new is held.
        if let (Some(h), Some(v)) = (held, wanted_version) {
            if is_trusted(h) && pack_version(h) >= Some(v) {
                continue;
            }
        }
        let mut refuse = |reason: String, remember: bool| {
            if remember {
                failed.insert(entry.pack_sha256.clone());
            }
            summary.refused.push((entry.pack_id.clone(), reason));
        };
        if !is_valid_canonical_id(&entry.pack_id) || wanted_version.is_none() {
            refuse("invalid pack_id or pack_version".to_string(), true);
            continue;
        }
        if !download_url_allowed(platform_url, &entry.download_url) {
            refuse(format!("download_url not allowed: {}", entry.download_url), true);
            continue;
        }
        let bytes = match fetch(&entry.download_url) {
            Ok(b) => b,
            Err(e) => {
                refuse(e, false);
                continue;
            }
        };
        if sha256_hex(&bytes) != entry.pack_sha256 {
            refuse("archive SHA-256 does not match the index".to_string(), true);
            continue;
        }
        let pack = match load_pack_from_zip_bytes(&bytes, &entry.download_url) {
            Ok(p) => p,
            Err(e) => {
                refuse(format!("archive refused: {}", e), true);
                continue;
            }
        };
        if pack.manifest.pack_id != entry.pack_id || pack.manifest.pack_version.as_deref() != Some(entry.pack_version.as_str()) {
            refuse("archive names another pack or version than the index".to_string(), true);
            continue;
        }
        if pack.verification.status != PackVerificationStatus::VerifiedTrustedKey {
            refuse(format!("not signed with a trusted key ({:?})", pack.verification.status), true);
            continue;
        }
        if held.is_some_and(|h| !supersedes(&pack, h)) {
            continue;
        }
        // Over the held file when it lives here, so one file holds one pack.
        let target = held
            .map(|h| Path::new(&h.source_path))
            .filter(|p| p.parent() == Some(data_packs))
            .map(Path::to_path_buf)
            .unwrap_or_else(|| data_packs.join(format!("{}.onehundo", entry.pack_id)));
        if let Err(e) = write_pack(&bytes, &entry.pack_id, &target) {
            refuse(format!("could not write {}: {}", target.display(), e), false);
            continue;
        }
        summary.installed.push(format!("{} {}", entry.pack_id, entry.pack_version));
        held_packs.insert_pack(pack);
    }
    summary
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_hosts_are_the_platform_or_its_cdn_over_https() {
        let p = "https://onehundo.org";
        assert!(download_url_allowed(p, "https://cdn.onehundo.org/packs/a.onehundo"));
        assert!(download_url_allowed("https://onehundo.org/", "https://onehundo.org/packs/a.onehundo"));
        assert!(download_url_allowed(p, "HTTPS://CDN.onehundo.org/packs/a.onehundo"));
        assert!(!download_url_allowed(p, "http://cdn.onehundo.org/packs/a.onehundo"));
        assert!(!download_url_allowed(p, "https://evil.example/packs/a.onehundo"));
        assert!(!download_url_allowed(p, "https://cdn.onehundo.org.evil.example/a.onehundo"));
        assert!(!download_url_allowed(p, "https://user@cdn.onehundo.org/a.onehundo"));
        assert!(!download_url_allowed(p, "https://cdn.onehundo.org:8443/a.onehundo"));
        assert!(!download_url_allowed(p, "file:///etc/passwd"));
        assert!(download_url_allowed("http://127.0.0.1:4000", "http://127.0.0.1:4000/packs/a.onehundo"));
        assert!(!download_url_allowed("http://127.0.0.1:4000", "http://127.0.0.1:4001/packs/a.onehundo"));
        assert!(!download_url_allowed("http://example.org", "http://example.org/a.onehundo"));
    }
}
