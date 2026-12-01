//! What the tracked game's next unlock counts as, for the Status tab, Library and tray (DESIGN.md
//! §15). Display only: the daemon classifies each event (`core::trust`), and the platform re-derives
//! it. When in doubt this says self-reported.

use crate::core::session::SessionInfo;
use crate::core::trust::TrustClassification;
use crate::core::types::{IngestionPlane, ProgressionMode};
use crate::diagnostics::GameHealthSnapshot;
use crate::packs::manifest::PackSummary;
use crate::packs::signature::PackVerificationStatus;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnlockTrust {
    Trusted {
        /// "Pack 0.7.2 · onehundo-official-2026-12"
        pack: String,
    },
    SelfReported {
        reason: &'static str,
    },
}

impl UnlockTrust {
    pub fn for_game(snap: &GameHealthSnapshot, canonical_game_id: &str) -> Self {
        let mut trusted = None;
        for session in snap
            .sessions
            .iter()
            .filter(|s| s.active && s.canonical_game_id == canonical_game_id)
        {
            match Self::for_session(snap, session) {
                Self::SelfReported { reason } => return Self::SelfReported { reason },
                verified => trusted = Some(verified),
            }
        }
        trusted.unwrap_or_else(|| Self::SelfReported {
            reason: Self::reason_without_session(snap, canonical_game_id),
        })
    }

    fn for_session(snap: &GameHealthSnapshot, session: &SessionInfo) -> Self {
        let pack = find_pack(snap, session.matched_pack_id.as_deref());
        let reason = if session.progression_mode == ProgressionMode::Spectator {
            "spectator mode"
        } else if session.fair_play_violation.is_some() {
            "fair-play violation"
        } else if let Some(reason) = pack_reason(pack) {
            reason
        } else if session.ingestion_plane == IngestionPlane::ExternalObservation {
            "imported progress"
        } else if session.trust_classification != TrustClassification::Trusted {
            "session not verified"
        } else {
            let pack = pack
                .map(|p| {
                    [p.pack_version.as_deref(), p.verification.key_id.as_deref()]
                        .into_iter()
                        .flatten()
                        .collect::<Vec<_>>()
                        .join(" · ")
                })
                .unwrap_or_default();
            return Self::Trusted { pack: format!("Pack {}", pack) };
        };
        Self::SelfReported { reason }
    }

    /// A running game nothing has connected from: no live evidence can arrive.
    fn reason_without_session(snap: &GameHealthSnapshot, canonical_game_id: &str) -> &'static str {
        if snap.active_progression_mode == ProgressionMode::Spectator {
            return "spectator mode";
        }
        let pack_id = snap
            .active_trackings
            .iter()
            .find(|t| t.canonical_game_id == canonical_game_id)
            .map(|t| t.pack_id.as_str())
            .or_else(|| {
                snap.library_games
                    .iter()
                    .find(|g| g.canonical_game_id == canonical_game_id)
                    .map(|g| g.pack_id.as_str())
            });
        pack_reason(find_pack(snap, pack_id)).unwrap_or("no live game connection")
    }

    pub fn is_trusted(&self) -> bool {
        matches!(self, Self::Trusted { .. })
    }

    /// The Status tab and Library line.
    pub fn label(&self) -> String {
        match self {
            Self::Trusted { .. } => "Unlocks count as: OneHundo, signed pack".to_string(),
            Self::SelfReported { reason } => {
                format!("Unlocks count as: Self-reported ({})", reason)
            }
        }
    }

    /// The tray's status line says it in brackets after the title.
    pub fn tray_label(&self) -> &'static str {
        match self {
            Self::Trusted { .. } => "signed pack",
            Self::SelfReported { .. } => "self-reported",
        }
    }
}

fn find_pack<'a>(snap: &'a GameHealthSnapshot, pack_id: Option<&str>) -> Option<&'a PackSummary> {
    snap.installed_packs
        .iter()
        .find(|p| Some(p.pack_id.as_str()) == pack_id)
}

/// Why this pack's unlocks can't be trusted, if they can't.
fn pack_reason(pack: Option<&PackSummary>) -> Option<&'static str> {
    match pack.map(|p| p.verification.status) {
        None => Some("no pack matched"),
        Some(PackVerificationStatus::Unsigned) => Some("unsigned pack"),
        Some(PackVerificationStatus::VerifiedUnknownKey) => Some("pack signed with an unknown key"),
        Some(PackVerificationStatus::InvalidSignature) => Some("invalid pack signature"),
        Some(PackVerificationStatus::VerifiedTrustedKey) => None,
    }
}
