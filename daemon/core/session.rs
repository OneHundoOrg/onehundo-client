use super::types::{
    is_valid_uuid, now_rfc3339, FairPlayViolation, IngestionPlane, ProgressionMode, TrustTier,
};
use super::trust::TrustClassification;
use crate::packs::signature::PackVerificationStatus;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub producer_id: String,
    pub canonical_game_id: String,
    pub matched_pack_id: Option<String>,
    pub ingestion_plane: IngestionPlane,
    pub progression_mode: ProgressionMode,
    pub initial_trust_tier: TrustTier,
    pub active_trust_tier: TrustTier,
    pub downgrade_reason: Option<String>,
    pub last_sequence_number: u64,
    pub frame_snapshots_evaluated: u64,
    pub frame_gaps_recorded: u64,
    pub evaluation_incomplete: bool,
    pub started_at: String,
    pub active: bool,
    /// Verification of the matched pack's signature, when a pack matched.
    #[serde(default)]
    pub pack_verification: Option<PackVerificationStatus>,
    /// First fair-play violation in this session, recorded whatever the trust tier.
    #[serde(default)]
    pub fair_play_violation: Option<String>,
    /// What this session's live unlocks are classified as (`core::trust`).
    #[serde(default)]
    pub trust_classification: TrustClassification,
    /// The matched pack enables `profiles.semantic` and lists this producer (ADR-005).
    #[serde(default)]
    pub semantic_producer_allowed: bool,
    /// The matched pack enables `profiles.memory` (ADR-005 amendment, 2026-12-29).
    #[serde(default)]
    pub memory_profile_allowed: bool,
}

impl SessionInfo {
    pub fn is_downgraded(&self) -> bool {
        self.active_trust_tier < self.initial_trust_tier
    }

    pub fn is_fair_play_clean(&self) -> bool {
        self.fair_play_violation.is_none()
    }

    /// Live plane + trusted-key pack + no fair-play violation, with `profiles.memory.enabled`
    /// for Plane A or an enabled listed producer for Plane B (ADR-005). Individual events still
    /// need live evidence and a non-`REJECTED` state (`core::trust::derive_trust_classification`).
    pub fn refresh_trust_classification(&mut self) {
        let live = match self.ingestion_plane {
            IngestionPlane::MemoryArena => self.memory_profile_allowed,
            IngestionPlane::SemanticEvent => self.semantic_producer_allowed,
            IngestionPlane::ExternalObservation => false,
        };
        self.trust_classification = if live
            && self.pack_verification == Some(PackVerificationStatus::VerifiedTrustedKey)
            && self.is_fair_play_clean()
        {
            TrustClassification::Trusted
        } else {
            TrustClassification::SelfReported
        };
    }

    pub fn set_pack(
        &mut self,
        status: Option<PackVerificationStatus>,
        semantic_producer_allowed: bool,
        memory_profile_allowed: bool,
    ) {
        self.pack_verification = status;
        self.semantic_producer_allowed = semantic_producer_allowed;
        self.memory_profile_allowed = memory_profile_allowed;
        self.refresh_trust_classification();
    }
}

#[derive(Debug, Default)]
pub struct SessionManager {
    sessions: HashMap<String, SessionInfo>,
}

impl SessionManager {
    pub fn new() -> Self {
        Self {
            sessions: HashMap::new(),
        }
    }

    // Public API used by the engine and integration tests; a parameter struct would
    // change that contract for no behavioural gain.
    #[allow(clippy::too_many_arguments)]
    pub fn start_session(
        &mut self,
        session_id: String,
        producer_id: String,
        canonical_game_id: String,
        matched_pack_id: Option<String>,
        ingestion_plane: IngestionPlane,
        progression_mode: ProgressionMode,
        trust_tier: TrustTier,
    ) -> SessionInfo {
        let sid = if is_valid_uuid(&session_id) {
            session_id
        } else {
            super::config::generate_uuid_v4()
        };
        let info = SessionInfo {
            session_id: sid.clone(),
            producer_id,
            canonical_game_id,
            matched_pack_id,
            ingestion_plane,
            progression_mode,
            initial_trust_tier: trust_tier,
            active_trust_tier: trust_tier,
            downgrade_reason: None,
            last_sequence_number: 0,
            frame_snapshots_evaluated: 0,
            frame_gaps_recorded: 0,
            evaluation_incomplete: false,
            started_at: now_rfc3339(),
            active: true,
            pack_verification: None,
            fair_play_violation: None,
            trust_classification: TrustClassification::SelfReported,
            semantic_producer_allowed: false,
            memory_profile_allowed: false,
        };
        self.sessions.insert(sid, info.clone());
        info
    }

    pub fn get(&self, session_id: &str) -> Option<&SessionInfo> {
        self.sessions.get(session_id)
    }

    pub fn get_mut(&mut self, session_id: &str) -> Option<&mut SessionInfo> {
        self.sessions.get_mut(session_id)
    }

    pub fn set_mode(&mut self, session_id: Option<&str>, mode: ProgressionMode) -> Vec<SessionInfo> {
        let mut updated = Vec::new();
        if let Some(sid) = session_id {
            if let Some(s) = self.sessions.get_mut(sid) {
                s.progression_mode = mode;
                updated.push(s.clone());
            }
        } else {
            for s in self.sessions.values_mut() {
                if s.active {
                    s.progression_mode = mode;
                    updated.push(s.clone());
                }
            }
            updated.sort_by(|a, b| a.session_id.cmp(&b.session_id));
        }
        updated
    }

    /// Dual-lane trust invariant:
    /// If a VERIFIED_INTEGRATION or COMPETITIVE session triggers disallowed fair-play actions
    /// (e.g. save-state load, cheat/memory-poke toggle, debug console override),
    /// automatically downgrade the session to LOCAL rather than deleting progress or crashing.
    pub fn trigger_fair_play_violation(
        &mut self,
        session_id: &str,
        violation: FairPlayViolation,
    ) -> Option<(TrustTier, TrustTier, String)> {
        let s = self.sessions.get_mut(session_id)?;
        // Any violation makes the session's unlocks SELF_REPORTED, even in a LOCAL session.
        if s.fair_play_violation.is_none() {
            s.fair_play_violation = Some(violation.as_str().to_string());
        }
        s.refresh_trust_classification();
        let prev = s.active_trust_tier;
        if prev > TrustTier::Local {
            s.active_trust_tier = TrustTier::Local;
            let reason = violation.as_str().to_string();
            s.downgrade_reason = Some(reason.clone());
            return Some((prev, TrustTier::Local, reason));
        }
        None
    }

    pub fn record_frame_gap(&mut self, session_id: &str, gap_count: u64) {
        if let Some(s) = self.sessions.get_mut(session_id) {
            s.frame_gaps_recorded += gap_count.max(1);
            s.evaluation_incomplete = true;
        }
    }

    pub fn end_session(&mut self, session_id: &str) {
        if let Some(s) = self.sessions.get_mut(session_id) {
            s.active = false;
        }
    }

    pub fn all_sessions(&self) -> Vec<SessionInfo> {
        let mut out: Vec<SessionInfo> = self.sessions.values().cloned().collect();
        out.sort_by(|a, b| b.started_at.cmp(&a.started_at).then_with(|| a.session_id.cmp(&b.session_id)));
        out
    }
}
