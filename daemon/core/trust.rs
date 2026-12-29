//! `TRUSTED` vs. `SELF_REPORTED` (`onehundo-protocol` `instructions/server-and-ecosystem.md` §4).
//!
//! A derived label, never a fifth dimension: it doesn't change `progression_mode`, `trust_tier`,
//! `evidence_class` or `verification_state`. An event is `TRUSTED` only when it is live runtime
//! evidence from a pack verified with a trusted publisher key, in a session with no fair-play
//! violation, and not `REJECTED`; a Plane B event also needs a producer the pack enables and lists
//! (ADR-005). Save, trophy and export imports, manual records, and packs that are unsigned, signed
//! by an unknown key or invalid are always `SELF_REPORTED`. The platform re-derives the value and
//! never upgrades it.

use crate::core::types::{EventKind, EvidenceClass, IngestionPlane, VerificationState};
use crate::packs::manifest::LoadedPack;
use crate::packs::signature::PackVerificationStatus;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum TrustClassification {
    Trusted,
    #[default]
    SelfReported,
}

impl TrustClassification {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Trusted => "TRUSTED",
            Self::SelfReported => "SELF_REPORTED",
        }
    }

    pub fn from_str_strict(s: &str) -> Option<Self> {
        match s {
            "TRUSTED" => Some(Self::Trusted),
            "SELF_REPORTED" => Some(Self::SelfReported),
            _ => None,
        }
    }

    /// Sentence-case label for Game Health.
    pub fn label(self) -> &'static str {
        match self {
            Self::Trusted => "Trusted",
            Self::SelfReported => "Self-reported",
        }
    }
}

/// How the daemon obtained the evidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum SourceKind {
    /// Plane A memory evaluation or Plane B semantic events from a running game.
    LiveRuntime,
    /// Plane C save, trophy or export files the daemon read from disk.
    FileImport,
    /// Records a person or tool handed to the daemon.
    Manual,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LiveRuntime => "LIVE_RUNTIME",
            Self::FileImport => "FILE_IMPORT",
            Self::Manual => "MANUAL",
        }
    }
}

/// OpenAPI `EventProvenance`: where an event came from and which pack judged it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventProvenance {
    pub source_kind: SourceKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_verification: Option<PackVerificationStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_key_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack_key_fingerprint: Option<String>,
    /// Plane of a `LIVE_RUNTIME` event (ADR-005); absent on imports and on rows journaled before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ingestion_plane: Option<IngestionPlane>,
}

impl EventProvenance {
    pub fn new(source_kind: SourceKind) -> Self {
        Self {
            source_kind,
            pack_id: None,
            pack_version: None,
            pack_sha256: None,
            pack_verification: None,
            pack_key_id: None,
            pack_key_fingerprint: None,
            ingestion_plane: None,
        }
    }

    pub fn with_pack(source_kind: SourceKind, pack: Option<&LoadedPack>) -> Self {
        let mut p = Self::new(source_kind);
        if let Some(pack) = pack {
            p.pack_id = Some(pack.manifest.pack_id.clone());
            p.pack_version = pack.manifest.pack_version.clone();
            p.pack_sha256 = Some(pack.pack_sha256.clone());
            p.pack_verification = Some(pack.verification.status);
            p.pack_key_id = pack.verification.key_id.clone();
            p.pack_key_fingerprint = pack.verification.fingerprint.clone();
        }
        p
    }

    /// A live event from `plane` (Plane A or B; never Plane C, which is a file import).
    pub fn live(pack: Option<&LoadedPack>, plane: IngestionPlane) -> Self {
        debug_assert!(plane != IngestionPlane::ExternalObservation);
        Self { ingestion_plane: Some(plane), ..Self::with_pack(SourceKind::LiveRuntime, pack) }
    }
}

/// ADR-005: the pack enables `profiles.semantic` and lists `producer_id` in its `producer_ids`.
pub fn semantic_producer_allowed(pack: Option<&LoadedPack>, producer_id: &str) -> bool {
    pack.and_then(|p| p.manifest.profiles.semantic.as_ref())
        .is_some_and(|s| s.enabled && s.producer_ids.iter().any(|pid| pid == producer_id))
}

/// ADR-005 amendment (2026-12-29): the pack enables `profiles.memory`, so a Plane B-only pack
/// cannot qualify as `TRUSTED` by claiming `MEMORY_ARENA`.
pub fn memory_profile_allowed(pack: Option<&LoadedPack>) -> bool {
    pack.and_then(|p| p.manifest.profiles.memory.as_ref())
        .is_some_and(|m| m.enabled)
}

/// The daemon rule (§4.2). `session_fair_play_clean` is false for events outside a known session.
/// `plane_allowed` is `memory_profile_allowed` for Plane A (`MEMORY_ARENA`) and
/// `semantic_producer_allowed` for Plane B (`SEMANTIC_EVENT`, or absent plane on pre-ADR-005
/// events; rule 6).
pub fn derive_trust_classification(
    event_kind: EventKind,
    evidence_class: EvidenceClass,
    verification_state: VerificationState,
    provenance: &EventProvenance,
    session_fair_play_clean: bool,
    plane_allowed: bool,
) -> TrustClassification {
    let live = provenance.source_kind == SourceKind::LiveRuntime
        && event_kind != EventKind::ObservationImport
        && matches!(
            evidence_class,
            EvidenceClass::DirectIntegrationEvent | EvidenceClass::RuntimeObserved
        );
    let trusted = live
        && provenance.pack_verification == Some(PackVerificationStatus::VerifiedTrustedKey)
        && session_fair_play_clean
        && verification_state != VerificationState::Rejected
        && matches!(
            provenance.ingestion_plane,
            None | Some(IngestionPlane::SemanticEvent | IngestionPlane::MemoryArena)
        )
        && plane_allowed;
    if trusted {
        TrustClassification::Trusted
    } else {
        TrustClassification::SelfReported
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prov(kind: SourceKind, status: Option<PackVerificationStatus>) -> EventProvenance {
        EventProvenance {
            pack_verification: status,
            ingestion_plane: (kind == SourceKind::LiveRuntime).then_some(IngestionPlane::SemanticEvent),
            ..EventProvenance::new(kind)
        }
    }

    #[test]
    fn only_live_trusted_key_clean_sessions_are_trusted() {
        use PackVerificationStatus::*;
        let trusted = prov(SourceKind::LiveRuntime, Some(VerifiedTrustedKey));
        let d = |k, e, v, p: &EventProvenance, clean| derive_trust_classification(k, e, v, p, clean, true);
        let ok = TrustClassification::Trusted;
        let sr = TrustClassification::SelfReported;
        assert_eq!(d(EventKind::UnlockRequest, EvidenceClass::DirectIntegrationEvent, VerificationState::Verified, &trusted, true), ok);
        assert_eq!(d(EventKind::StatSet, EvidenceClass::RuntimeObserved, VerificationState::Unverified, &trusted, true), ok);
        assert_eq!(d(EventKind::UnlockRequest, EvidenceClass::RuntimeObserved, VerificationState::Unverified, &trusted, false), sr);
        assert_eq!(d(EventKind::UnlockRequest, EvidenceClass::RuntimeObserved, VerificationState::Rejected, &trusted, true), sr);
        assert_eq!(d(EventKind::UnlockRequest, EvidenceClass::Inferred, VerificationState::Pending, &trusted, true), sr);
        assert_eq!(d(EventKind::ObservationImport, EvidenceClass::RuntimeObserved, VerificationState::Unverified, &trusted, true), sr);
        for status in [None, Some(VerifiedUnknownKey), Some(Unsigned), Some(InvalidSignature)] {
            let p = prov(SourceKind::LiveRuntime, status);
            assert_eq!(d(EventKind::UnlockRequest, EvidenceClass::DirectIntegrationEvent, VerificationState::Verified, &p, true), sr, "{:?}", status);
        }
        for kind in [SourceKind::FileImport, SourceKind::Manual] {
            let p = prov(kind, Some(VerifiedTrustedKey));
            assert_eq!(d(EventKind::UnlockRequest, EvidenceClass::DirectIntegrationEvent, VerificationState::Verified, &p, true), sr, "{:?}", kind);
        }
    }

    #[test]
    fn plane_b_needs_an_enabled_listed_producer_and_plane_a_needs_memory_enabled() {
        use PackVerificationStatus::VerifiedTrustedKey;
        let unlock = |p: &EventProvenance, allowed| {
            derive_trust_classification(EventKind::UnlockRequest, EvidenceClass::RuntimeObserved, VerificationState::Verified, p, true, allowed)
        };
        let plane_b = prov(SourceKind::LiveRuntime, Some(VerifiedTrustedKey));
        assert_eq!(unlock(&plane_b, true), TrustClassification::Trusted);
        assert_eq!(unlock(&plane_b, false), TrustClassification::SelfReported, "the plane decides, not evidence_class");
        let no_plane = EventProvenance { ingestion_plane: None, ..plane_b.clone() };
        assert_eq!(unlock(&no_plane, false), TrustClassification::SelfReported, "a missing plane counts as Plane B");
        let plane_a = EventProvenance { ingestion_plane: Some(IngestionPlane::MemoryArena), ..plane_b.clone() };
        assert_eq!(unlock(&plane_a, true), TrustClassification::Trusted);
        assert_eq!(unlock(&plane_a, false), TrustClassification::SelfReported, "Plane A requires profiles.memory.enabled");
        let plane_c = EventProvenance { ingestion_plane: Some(IngestionPlane::ExternalObservation), ..plane_b };
        assert_eq!(unlock(&plane_c, true), TrustClassification::SelfReported, "Plane C is never TRUSTED");
    }

    #[test]
    fn provenance_serializes_to_the_openapi_shape() {
        let v = serde_json::to_value(prov(SourceKind::FileImport, Some(PackVerificationStatus::Unsigned))).unwrap();
        assert_eq!(v, serde_json::json!({"source_kind": "FILE_IMPORT", "pack_verification": "UNSIGNED"}));
        let live = serde_json::to_value(EventProvenance::live(None, IngestionPlane::MemoryArena)).unwrap();
        assert_eq!(live, serde_json::json!({"source_kind": "LIVE_RUNTIME", "ingestion_plane": "MEMORY_ARENA"}));
    }
}
