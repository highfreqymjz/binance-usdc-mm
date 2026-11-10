//! Particle approximation sensitivity; empirical stability is not model accuracy.
use super::{
    Budget,
    inference::{Belief, Diagnostics, HiddenModel, Observation},
    numeric::Random,
};
use serde::{Deserialize, Serialize};
use trading_types::Result;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterRequest {
    pub minimum_paths: usize,
    pub maximum_paths: usize,
    pub minimum_ess_fraction: f64,
    pub maximum_weight: f64,
    pub log_evidence_tolerance: f64,
    pub seed: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterReport {
    pub trials: Vec<Diagnostics>,
    pub stabilized: bool,
    pub paths: usize,
    pub log_evidence_change: Option<f64>,
}
/// Retry from the SAME old belief, not from a posterior that already used this
/// batch. Failure does not commit any of the trial posteriors.
pub fn update(
    belief: &mut Belief,
    model: &HiddenModel,
    observation: &Observation,
    r: &FilterRequest,
    budget: &Budget,
) -> Result<FilterReport> {
    belief.validate(model, budget)?;
    if r.minimum_paths == 0
        || r.maximum_paths < r.minimum_paths
        || r.maximum_paths > budget.states
        || !r.minimum_ess_fraction.is_finite()
        || !(0.0..=1.0).contains(&r.minimum_ess_fraction)
        || !r.maximum_weight.is_finite()
        || r.maximum_weight <= 0.0
        || r.maximum_weight > 1.0
        || !r.log_evidence_tolerance.is_finite()
        || r.log_evidence_tolerance < 0.0
    {
        return Err("invalid adaptive filter contract".into());
    }
    let mut paths = r.minimum_paths;
    let mut trials: Vec<Diagnostics> = Vec::new();
    let mut change = None;
    loop {
        let mut trial = belief.clone();
        let diagnostic =
            trial.update(model, observation, paths, &mut Random::new(r.seed), budget)?;
        if let Some(old) = trials.last() {
            change = Some((diagnostic.log_evidence - old.log_evidence).abs());
        }
        let stable = change.is_some_and(|v| v <= r.log_evidence_tolerance)
            && diagnostic.effective_samples >= r.minimum_ess_fraction * diagnostic.particles as f64
            && diagnostic.maximum_normalized_weight <= r.maximum_weight;
        trials.push(diagnostic);
        if stable {
            *belief = trial;
            return Ok(FilterReport {
                trials,
                stabilized: true,
                paths,
                log_evidence_change: change,
            });
        }
        if paths == r.maximum_paths {
            return Ok(FilterReport {
                trials,
                stabilized: false,
                paths,
                log_evidence_change: change,
            });
        }
        paths = paths.saturating_mul(2).min(r.maximum_paths);
    }
}
