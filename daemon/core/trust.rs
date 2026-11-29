//! `TRUSTED` vs. `SELF_REPORTED` (`onehundo-protocol` `instructions/server-and-ecosystem.md` §4).
//!
//! A derived label, never a fifth dimension: it doesn't change `progression_mode`, `trust_tier`,
//! `evidence_class` or `verification_state`. An event is `TRUSTED` only when it is live runtime
//! evidence from a pack verified with a trusted publisher key, in a session with no fair-play
//! violation, and not `REJECTED`. Save, trophy and export imports, manual records, and packs that
//! are unsigned, signed by an unknown key or invalid are always `SELF_REPORTED`. The platform
//! re-derives the value and never upgrades it.

use crate::core::types::{EventKind, EvidenceClass, VerificationState};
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
}

/// The daemon rule (§4.2). `session_fair_play_clean` is false for events outside a known session.
pub fn derive_trust_classification(
    event_kind: EventKind,
    evidence_class: EvidenceClass,
    verification_state: VerificationState,
    provenance: &EventProvenance,
    session_fair_play_clean: bool,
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
        && verification_state != VerificationState::Rejected;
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
            ..EventProvenance::new(kind)
        }
    }

    #[test]
    fn only_live_trusted_key_clean_sessions_are_trusted() {
        use PackVerificationStatus::*;
        let trusted = prov(SourceKind::LiveRuntime, Some(VerifiedTrustedKey));
        let d = |k, e, v, p: &EventProvenance, clean| derive_trust_classification(k, e, v, p, clean);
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
    fn provenance_serializes_to_the_openapi_shape() {
        let v = serde_json::to_value(prov(SourceKind::FileImport, Some(PackVerificationStatus::Unsigned))).unwrap();
        assert_eq!(v, serde_json::json!({"source_kind": "FILE_IMPORT", "pack_verification": "UNSIGNED"}));
    }
}
