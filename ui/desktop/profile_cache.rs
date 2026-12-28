//! Compact desktop profile summary (`GET /v1/profile`, protocol ADR-008).
//! Caches the last valid answer atomically at `<data_dir>/cache/profile.json` (`0600`).

use crate::core::config::write_secret_file;
use crate::sync::http::http_request;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProfileRecentUnlock {
    pub game_id: String,
    pub game_title: String,
    pub edition_id: String,
    pub achievement_id: String,
    pub achievement_title: String,
    pub unlocked_at: Option<String>,
    pub provenance_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProfileSummary {
    pub username: Option<String>,
    pub display_name: Option<String>,
    pub recent_unlocks: Vec<ProfileRecentUnlock>,
}

pub fn cache_path(data_dir: &Path) -> PathBuf {
    data_dir.join("cache").join("profile.json")
}

pub fn load_cached(data_dir: &Path) -> Option<ProfileSummary> {
    let raw = fs::read_to_string(cache_path(data_dir)).ok()?;
    serde_json::from_str::<ProfileSummary>(&raw).ok()
}

pub fn save_cached(data_dir: &Path, summary: &ProfileSummary) -> Result<(), String> {
    let path = cache_path(data_dir);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("profile cache mkdir: {}", e))?;
    }
    let bytes = serde_json::to_vec(summary).map_err(|e| format!("profile cache encode: {}", e))?;
    write_secret_file(&path, &bytes).map_err(|e| format!("profile cache write: {}", e))
}

/// Fetches `GET /v1/profile` with a bearer token (API key or device token).
pub fn fetch_remote(platform_url: &str, bearer_token: &str) -> Result<ProfileSummary, String> {
    let base = platform_url.trim_end_matches('/');
    let url = format!("{}/v1/profile", base);
    let resp = http_request("GET", &url, Some(bearer_token), None, None)?;
    if resp.status >= 300 {
        return Err(format!("GET /v1/profile failed ({})", resp.status));
    }
    serde_json::from_str::<ProfileSummary>(&resp.body)
        .map_err(|e| format!("invalid /v1/profile JSON: {}", e))
}

/// Formats unlock time preserving source precision; returns `"Date unknown"` when missing.
pub fn format_unlock_date(unlocked_at: Option<&str>) -> String {
    match unlocked_at.map(str::trim).filter(|s| !s.is_empty()) {
        None => "Date unknown".to_string(),
        Some(ts) => ts.split('T').next().unwrap_or(ts).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_unlock_date_preserves_precision_and_unknown() {
        assert_eq!(format_unlock_date(None), "Date unknown");
        assert_eq!(format_unlock_date(Some("")), "Date unknown");
        assert_eq!(format_unlock_date(Some("2026-12-28")), "2026-12-28");
        assert_eq!(
            format_unlock_date(Some("2026-12-28T09:15:00Z")),
            "2026-12-28"
        );
    }

    #[test]
    fn cache_round_trips_summary() {
        let dir = std::env::temp_dir().join(format!("onehundo-profile-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let summary = ProfileSummary {
            username: Some("player".to_string()),
            display_name: Some("Player".to_string()),
            recent_unlocks: vec![ProfileRecentUnlock {
                game_id: "made-up".to_string(),
                game_title: "Made-up".to_string(),
                edition_id: "steam-1".to_string(),
                achievement_id: "a1".to_string(),
                achievement_title: "First".to_string(),
                unlocked_at: Some("2026-12-28T09:15:00Z".to_string()),
                provenance_label: "Verified".to_string(),
            }],
        };
        save_cached(&dir, &summary).expect("save");
        assert_eq!(load_cached(&dir), Some(summary));
        let _ = fs::remove_dir_all(&dir);
    }
}
