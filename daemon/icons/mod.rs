//! Source-gated achievement icon local cache & resolver.
//!
//! Icons downloaded from Steam or PSN are stored under `<data_dir>/cache/achievement-icons/`
//! keyed by `(source_platform, canonical_game_id, achievement_id, variant)` and resolved ONLY when
//! the unlock's origin strictly matches (`psn` -> PSN icon, `steam` -> Steam icon).

use crate::sync::http::http_get_bytes;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const BLOODBORNE_CANONICAL_GAME_ID: &str = "sony.bloodborne";
pub const DARK_SOULS_3_CANONICAL_GAME_ID: &str = "bandai_namco.dark_souls_3";
pub const MAX_ICON_BYTES: usize = 10 * 1024 * 1024;
const IMAGE_EXTS: &[&str] = &["png", "jpg", "webp", "gif"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconPlatform {
    Steam,
    Psn,
}

impl IconPlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Steam => "steam",
            Self::Psn => "psn",
        }
    }

    /// Strict source gating: only explicit `"psn"` or `"steam"` platform-sync unlocks may
    /// resolve cached platform icons. Emulator trophy dirs (`"psn_trophy"`), Goldberg exports
    /// (`"steam_api"`), `bbport`, `onehundo_trusted`, `self_reported`, etc. always return `None`.
    pub fn from_unlock_source(raw: &str) -> Option<Self> {
        let clean = raw.trim();
        if clean.eq_ignore_ascii_case("psn") {
            Some(Self::Psn)
        } else if clean.eq_ignore_ascii_case("steam") {
            Some(Self::Steam)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IconVariant {
    Unlocked,
    Locked,
}

impl IconVariant {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unlocked => "unlocked",
            Self::Locked => "locked",
        }
    }
}

pub fn icon_cache_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("cache").join("achievement-icons")
}

pub fn is_safe_segment(seg: &str) -> bool {
    if seg.is_empty() || seg.len() > 128 {
        return false;
    }
    if seg.contains("..") || seg.contains('/') || seg.contains('\\') {
        return false;
    }
    let mut chars = seg.bytes();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_ascii_alphanumeric() {
        return false;
    }
    chars.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

pub fn normalize_canonical_game_id(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "sony.bloodborne"
        | "bloodborne"
        | "psn-provisional-bloodborne-ps4"
        | "bloodborne-ps4"
        | "psn.cusa03173"
        | "cusa03173" => BLOODBORNE_CANONICAL_GAME_ID.to_string(),
        "bandai_namco.dark_souls_3"
        | "dark-souls-3"
        | "dark_souls_3"
        | "dark-souls-3-steam"
        | "steam-374320"
        | "steam.374320"
        | "374320" => DARK_SOULS_3_CANONICAL_GAME_ID.to_string(),
        _ => trimmed.to_string(),
    }
}

fn game_id_candidates(canonical_game_id: &str) -> Vec<String> {
    let raw = canonical_game_id.trim();
    let normalized = normalize_canonical_game_id(raw);
    let mut out = Vec::new();
    if is_safe_segment(&normalized) {
        out.push(normalized);
    }
    if !raw.is_empty() && is_safe_segment(raw) && !out.iter().any(|existing| existing == raw) {
        out.push(raw.to_string());
    }
    out
}

pub fn validate_image_bytes(
    bytes: &[u8],
    content_type: Option<&str>,
) -> Result<&'static str, String> {
    if bytes.is_empty() {
        return Err("empty icon response".to_string());
    }
    if bytes.len() > MAX_ICON_BYTES {
        return Err(format!("icon exceeds {} byte limit", MAX_ICON_BYTES));
    }
    if let Some(ct) = content_type {
        let base = ct.split(';').next().unwrap_or("").trim().to_ascii_lowercase();
        if !base.is_empty()
            && !base.starts_with("image/")
            && base != "application/octet-stream"
        {
            return Err(format!("disallowed icon content-type '{}'", base));
        }
    }
    detect_image_ext(bytes).ok_or_else(|| "unrecognized or invalid raster image bytes".to_string())
}

fn detect_image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 24 && bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        if width > 0 && height > 0 {
            return Some("png");
        }
        return None;
    }
    if bytes.len() >= 4 && bytes.starts_with(b"\xFF\xD8\xFF") {
        return Some("jpg");
    }
    if bytes.len() >= 10 && (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        let width = u16::from_le_bytes([bytes[6], bytes[7]]);
        let height = u16::from_le_bytes([bytes[8], bytes[9]]);
        if width > 0 && height > 0 {
            return Some("gif");
        }
        return None;
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some("webp");
    }
    None
}

fn find_cached_file(
    cache_dir: &Path,
    platform: IconPlatform,
    canonical_game_id: &str,
    achievement_id: &str,
    variant: IconVariant,
) -> Option<PathBuf> {
    if !is_safe_segment(canonical_game_id) || !is_safe_segment(achievement_id) {
        return None;
    }
    if variant == IconVariant::Locked && platform != IconPlatform::Steam {
        return None;
    }
    let dir = cache_dir
        .join(platform.as_str())
        .join(canonical_game_id)
        .join(achievement_id);
    for ext in IMAGE_EXTS {
        let candidate = dir.join(format!("{}.{}", variant.as_str(), ext));
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() && meta.len() > 0 {
                return Some(candidate);
            }
        }
    }
    None
}

pub fn cache_icon_bytes(
    cache_dir: &Path,
    platform: IconPlatform,
    canonical_game_id: &str,
    achievement_id: &str,
    variant: IconVariant,
    bytes: &[u8],
    content_type: Option<&str>,
) -> Result<PathBuf, String> {
    let norm_game = normalize_canonical_game_id(canonical_game_id);
    if !is_safe_segment(&norm_game) {
        return Err(format!("unsafe canonical_game_id '{}'", canonical_game_id));
    }
    let ach = achievement_id.trim();
    if !is_safe_segment(ach) {
        return Err(format!("unsafe achievement_id '{}'", achievement_id));
    }
    if variant == IconVariant::Locked && platform != IconPlatform::Steam {
        return Err("locked variant is only supported for steam icons".to_string());
    }
    let ext = validate_image_bytes(bytes, content_type)?;
    let dir = cache_dir.join(platform.as_str()).join(&norm_game).join(ach);
    fs::create_dir_all(&dir)
        .map_err(|e| format!("failed creating icon cache dir '{}': {}", dir.display(), e))?;

    let target = dir.join(format!("{}.{}", variant.as_str(), ext));
    let tmp = dir.join(format!(
        ".{}.{}.{}.tmp",
        variant.as_str(),
        ext,
        std::process::id()
    ));
    let _ = fs::remove_file(&tmp);

    let write_res = (|| -> std::io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644));
        }
        fs::rename(&tmp, &target)?;
        Ok(())
    })();
    if let Err(e) = write_res {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "failed caching icon '{}': {}",
            target.display(),
            e
        ));
    }

    // Remove any stale alternate-extension file for the same variant.
    for other_ext in IMAGE_EXTS {
        if *other_ext != ext {
            let stale = dir.join(format!("{}.{}", variant.as_str(), other_ext));
            if stale.exists() {
                let _ = fs::remove_file(&stale);
            }
        }
    }

    Ok(target)
}

/// Downloads and caches one icon. This makes an outbound request: a caller in the daemon must
/// first check `DaemonEngine::cloud_base_url` (or `config.offline_mode`), since `--offline`
/// promises no outbound request of any kind.
pub fn cache_icon_from_url(
    cache_dir: &Path,
    platform: IconPlatform,
    canonical_game_id: &str,
    achievement_id: &str,
    variant: IconVariant,
    url: &str,
) -> Result<PathBuf, String> {
    let norm_game = normalize_canonical_game_id(canonical_game_id);
    let ach = achievement_id.trim();
    if let Some(existing) = find_cached_file(cache_dir, platform, &norm_game, ach, variant) {
        return Ok(existing);
    }

    let resp = http_get_bytes(url)?;
    if resp.status < 200 || resp.status >= 300 {
        return Err(format!("icon download returned HTTP {}", resp.status));
    }
    cache_icon_bytes(
        cache_dir,
        platform,
        &norm_game,
        ach,
        variant,
        &resp.body,
        resp.content_type.as_deref(),
    )
}

/// Resolves a locally cached icon ONLY when `unlock_source` strictly matches the cached
/// platform (`"psn"` -> PSN icon, `"steam"` -> Steam icon). Returns `None` for any other
/// source (such as `bbport`, `onehundo_trusted`, `self_reported`, `psn_trophy`, `steam_api`,
/// `live_runtime`, `file_import`, `manual`, or empty strings).
pub fn resolve_source_gated_icon(
    cache_dir: &Path,
    unlock_source: &str,
    canonical_game_id: &str,
    achievement_id: &str,
    variant: IconVariant,
) -> Option<PathBuf> {
    let platform = IconPlatform::from_unlock_source(unlock_source)?;
    let ach = achievement_id.trim();
    if !is_safe_segment(ach) {
        return None;
    }
    for game_id in game_id_candidates(canonical_game_id) {
        if let Some(path) = find_cached_file(cache_dir, platform, &game_id, ach, variant) {
            return Some(path);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_cache_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "onehundo-icon-test-{}-{}-{}",
            label,
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn minimal_png() -> Vec<u8> {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        // IHDR length = 13
        png.extend_from_slice(&13u32.to_be_bytes());
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&64u32.to_be_bytes());
        png.extend_from_slice(&64u32.to_be_bytes());
        png.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&[0u8; 4]);
        png
    }

    #[test]
    fn caches_downloaded_icons_idempotently_and_rejects_bad_payloads() {
        let dir = temp_cache_dir("download");
        let cache = icon_cache_dir(&dir);
        let png = minimal_png();
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_srv = Arc::clone(&hits);

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let png_srv = png.clone();
        let srv = thread::spawn(move || {
            for stream in listener.incoming().take(2) {
                let mut s = stream.unwrap();
                let mut buf = [0u8; 1024];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                if req.contains("GET /good.png ") {
                    hits_srv.fetch_add(1, Ordering::SeqCst);
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png_srv.len()
                    );
                    s.write_all(hdr.as_bytes()).unwrap();
                    s.write_all(&png_srv).unwrap();
                } else {
                    let body = b"<html>error</html>";
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    s.write_all(hdr.as_bytes()).unwrap();
                    s.write_all(body).unwrap();
                }
            }
        });

        let good_url = format!("http://{}/good.png", addr);
        let first = cache_icon_from_url(
            &cache,
            IconPlatform::Psn,
            "bloodborne",
            "0",
            IconVariant::Unlocked,
            &good_url,
        )
        .expect("downloads and caches valid PNG");
        assert!(first.exists());
        assert_eq!(fs::read(&first).unwrap(), png);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Second call uses cache without hitting HTTP server again.
        let second = cache_icon_from_url(
            &cache,
            IconPlatform::Psn,
            BLOODBORNE_CANONICAL_GAME_ID,
            "0",
            IconVariant::Unlocked,
            &good_url,
        )
        .expect("idempotent cache hit");
        assert_eq!(second, first);
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let bad_url = format!("http://{}/bad.html", addr);
        let err = cache_icon_from_url(
            &cache,
            IconPlatform::Steam,
            "steam-374320",
            "ACH_01",
            IconVariant::Unlocked,
            &bad_url,
        )
        .expect_err("rejects text/html payload");
        assert!(err.contains("content-type"), "err={err}");

        srv.join().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn enforces_strict_source_gating_and_path_safety() {
        let dir = temp_cache_dir("gating");
        let cache = icon_cache_dir(&dir);
        let png = minimal_png();

        let psn_path = cache_icon_bytes(
            &cache,
            IconPlatform::Psn,
            "sony.bloodborne",
            "29",
            IconVariant::Unlocked,
            &png,
            Some("image/png"),
        )
        .unwrap();
        let steam_path = cache_icon_bytes(
            &cache,
            IconPlatform::Steam,
            "374320",
            "NEW_ACHIEVEMENT_1_0",
            IconVariant::Unlocked,
            &png,
            Some("image/png"),
        )
        .unwrap();

        // Matching platform sources resolve cleanly (including game aliases).
        assert_eq!(
            resolve_source_gated_icon(
                &cache,
                "psn",
                "psn-provisional-bloodborne-ps4",
                "29",
                IconVariant::Unlocked
            ),
            Some(psn_path.clone())
        );
        assert_eq!(
            resolve_source_gated_icon(
                &cache,
                "steam",
                DARK_SOULS_3_CANONICAL_GAME_ID,
                "NEW_ACHIEVEMENT_1_0",
                IconVariant::Unlocked
            ),
            Some(steam_path.clone())
        );

        // Cross-platform or non-platform sources must NEVER resolve PSN/Steam icons.
        for disallowed in [
            "bbport",
            "onehundo_trusted",
            "self_reported",
            "live_runtime",
            "psn_trophy",
            "steam_api",
            "file_import",
            "manual",
            "",
        ] {
            assert_eq!(
                resolve_source_gated_icon(
                    &cache,
                    disallowed,
                    BLOODBORNE_CANONICAL_GAME_ID,
                    "29",
                    IconVariant::Unlocked
                ),
                None,
                "source '{}' must not resolve PSN icon",
                disallowed
            );
            assert_eq!(
                resolve_source_gated_icon(
                    &cache,
                    disallowed,
                    DARK_SOULS_3_CANONICAL_GAME_ID,
                    "NEW_ACHIEVEMENT_1_0",
                    IconVariant::Unlocked
                ),
                None,
                "source '{}' must not resolve Steam icon",
                disallowed
            );
        }

        // Cross-source mismatches fail cleanly.
        assert_eq!(
            resolve_source_gated_icon(
                &cache,
                "steam",
                BLOODBORNE_CANONICAL_GAME_ID,
                "29",
                IconVariant::Unlocked
            ),
            None
        );
        assert_eq!(
            resolve_source_gated_icon(
                &cache,
                "psn",
                DARK_SOULS_3_CANONICAL_GAME_ID,
                "NEW_ACHIEVEMENT_1_0",
                IconVariant::Unlocked
            ),
            None
        );

        // Path traversal is rejected.
        assert!(cache_icon_bytes(
            &cache,
            IconPlatform::Psn,
            "../etc",
            "29",
            IconVariant::Unlocked,
            &png,
            Some("image/png"),
        )
        .is_err());
        assert_eq!(
            resolve_source_gated_icon(
                &cache,
                "psn",
                "sony.bloodborne",
                "../../secret",
                IconVariant::Unlocked
            ),
            None
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
