use super::{
    Budget,
    inference::{Belief, HiddenModel},
    training::rewarm,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use trading_types::Result;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Support {
    pub minimum_spread_ticks: i64,
    pub maximum_spread_ticks: i64,
    pub maximum_order_lots: i64,
    pub maximum_inventory_lots: i64,
    pub minimum_reference: f64,
    pub maximum_reference: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Evidence {
    pub dataset_sha256: String,
    pub rules_version: u64,
    pub reference_version: String,
    pub training_cutoff: f64,
    pub validation_start: f64,
    pub validation_end: f64,
    pub joint_log_score: f64,
    pub tail_coverage_error: f64,
    pub action_sensitivity: f64,
    pub measured_compute_seconds: f64,
    pub own_execution_samples: u64,
    pub provenance: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artifact {
    pub schema: u32,
    pub symbol: String,
    pub version: u64,
    pub observation_semantics: String,
    pub features: Vec<String>,
    pub model: HiddenModel,
    pub support: Support,
    pub budget: Budget,
    pub evidence: Evidence,
    pub content_sha256: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Acceptance {
    pub maximum_tail_error: f64,
    pub maximum_action_sensitivity: f64,
    pub maximum_compute_seconds: f64,
    pub minimum_own_execution_samples: u64,
}
impl Artifact {
    fn digest(&self) -> Result<String> {
        let mut copy = self.clone();
        copy.content_sha256.clear();
        let bytes = serde_json::to_vec(&copy).map_err(|e| e.to_string())?;
        Ok(format!("{:x}", Sha256::digest(bytes)))
    }
    pub fn seal(mut self) -> Result<Self> {
        self.validate_fields()?;
        self.content_sha256 = self.digest()?;
        Ok(self)
    }
    fn validate_fields(&self) -> Result<()> {
        self.model.validate(&self.budget)?;
        let s = &self.support;
        let e = &self.evidence;
        if self.schema != 2
            || self.symbol.is_empty()
            || self.version == 0
            || self.observation_semantics.is_empty()
            || self.features.len() != self.model.parameters[0].channels[0].weights.len()
            || self.features.iter().any(String::is_empty)
            || self
                .features
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len()
                != self.features.len()
            || s.minimum_spread_ticks <= 0
            || s.maximum_spread_ticks < s.minimum_spread_ticks
            || s.maximum_order_lots <= 0
            || s.maximum_inventory_lots <= 0
            || !s.minimum_reference.is_finite()
            || !s.maximum_reference.is_finite()
            || s.minimum_reference <= 0.0
            || s.maximum_reference < s.minimum_reference
            || e.dataset_sha256.len() != 64
            || !e.dataset_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || e.rules_version == 0
            || e.reference_version.is_empty()
            || e.provenance.is_empty()
            || [
                e.training_cutoff,
                e.validation_start,
                e.validation_end,
                e.joint_log_score,
                e.tail_coverage_error,
                e.action_sensitivity,
                e.measured_compute_seconds,
            ]
            .iter()
            .any(|v| !v.is_finite())
            || e.validation_start <= e.training_cutoff
            || e.validation_end <= e.validation_start
            || e.tail_coverage_error < 0.0
            || e.action_sensitivity < 0.0
            || e.measured_compute_seconds < 0.0
        {
            return Err("incomplete/invalid model artifact contract".into());
        }
        Ok(())
    }
    pub fn verify(&self) -> Result<()> {
        self.validate_fields()?;
        if self.content_sha256 != self.digest()? {
            return Err("model artifact hash mismatch".into());
        }
        Ok(())
    }
    pub fn check_support(&self, belief: &Belief, order_lots: i64, inventory: i64) -> Result<()> {
        self.verify()?;
        belief.validate(&self.model, &self.budget)?;
        if belief.hypotheses.is_empty() {
            return Err("empty posterior has no calibrated support".into());
        }
        if order_lots < 0
            || order_lots > self.support.maximum_order_lots
            || inventory.checked_abs().ok_or("inventory overflow")?
                > self.support.maximum_inventory_lots
        {
            return Err("action outside calibrated size support".into());
        }
        for h in &belief.hypotheses {
            let (b, a) = h.market.best()?;
            let spread = a.checked_sub(b).ok_or("spread overflow")?;
            if !h.market.reference.is_finite()
                || spread < self.support.minimum_spread_ticks
                || spread > self.support.maximum_spread_ticks
                || h.market.reference < self.support.minimum_reference
                || h.market.reference > self.support.maximum_reference
            {
                return Err("market outside calibrated support".into());
            }
        }
        Ok(())
    }
    /// Returns a replacement only after all checks and full kernel rewarming.
    /// Caller commits it atomically with this artifact's version.
    pub fn activate(
        &self,
        current_version: u64,
        rules_version: u64,
        now: f64,
        accept: &Acceptance,
        belief: &Belief,
    ) -> Result<Belief> {
        self.verify()?;
        if [
            accept.maximum_tail_error,
            accept.maximum_action_sensitivity,
            accept.maximum_compute_seconds,
        ]
        .iter()
        .any(|v| !v.is_finite() || *v < 0.0)
            || !now.is_finite()
            || self.version <= current_version
            || self.evidence.rules_version != rules_version
            || self.evidence.validation_end > now
            || self.evidence.tail_coverage_error > accept.maximum_tail_error
            || self.evidence.action_sensitivity > accept.maximum_action_sensitivity
            || self.evidence.measured_compute_seconds > accept.maximum_compute_seconds
            || self.evidence.own_execution_samples < accept.minimum_own_execution_samples
        {
            return Err("candidate artifact did not pass deployment acceptance".into());
        }
        let next = rewarm(belief, &self.model)?;
        next.validate(&self.model, &self.budget)?;
        Ok(next)
    }
}
