//! Conditional control-value bounds. Arithmetic never supplies missing model,
//! information-sufficiency or causal-support assumptions.
//!
//! Path error certificates report the accumulated operator/value error along a
//! finite Bellman path. Policy suboptimality bounds certify how far the lifted
//! policy is from optimal within the declared scope. Scope gap reporting makes
//! explicit any domain restriction that voids the full-problem certificate.
//!
//! Arithmetic never supplies missing model, information-sufficiency or
//! causal-support assumptions. Unknown bounds stay `None`; the certificate is
//! non-rigorous and lists what is missing rather than fabricating a number.
use crate::Result;
use serde::{Deserialize, Serialize};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Basis {
    Analytic { argument_hash: String },
    Exhaustive { domain_hash: String },
    Empirical { data_hash: String },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bound {
    pub money: f64,
    pub basis: Basis,
}
impl Bound {
    fn rigorous(&self) -> Result<bool> {
        if !self.money.is_finite() || self.money < 0.0 {
            return Err("invalid operator-error money bound".into());
        }
        let hash = match &self.basis {
            Basis::Analytic { argument_hash } => argument_hash,
            Basis::Exhaustive { domain_hash } => domain_hash,
            Basis::Empirical { data_hash } => data_hash,
        };
        if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("bound lacks inspectable evidence identity".into());
        }
        // A content hash identifies supplied material; it does not verify an
        // analytic argument or exhaustive proof. No verifier is implemented.
        Ok(false)
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Contract {
    pub information_hash: String,
    pub model_hash: String,
    pub observation_hash: String,
    pub domain_hash: String,
    pub action_mapping_hash: String,
    pub terminal_hash: String,
    pub risk_hash: String,
    pub expires_ns: u64,
    pub terminal: Option<Bound>,
    pub operators: Vec<Option<Bound>>,
    pub policy_suboptimality: Option<Bound>,
    pub scope_gap: Option<Bound>,
    pub event_tail: Option<Bound>,
    /// Accumulated pathwise error across finite Bellman stages, distinct from
    /// per-operator error. `None` means the path error is unknown and the
    /// certificate is non-rigorous.
    pub path_error: Option<Bound>,
    pub nonexpansive_argument: Option<String>,
    pub implementable_policy_argument: Option<String>,
    /// A finite *pathwise* number of Bellman stages, not expected event count.
    pub maximum_stages: Option<usize>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Certificate {
    pub contract_hash: String,
    pub value_error: Option<f64>,
    pub path_error: Option<f64>,
    pub lifted_policy_regret: Option<f64>,
    pub rigorous: bool,
    pub missing: Vec<String>,
    pub expires_ns: u64,
}
impl Contract {
    pub fn certificate(&self) -> Result<Certificate> {
        for hash in [
            &self.information_hash,
            &self.model_hash,
            &self.observation_hash,
            &self.domain_hash,
            &self.action_mapping_hash,
            &self.terminal_hash,
            &self.risk_hash,
        ] {
            if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err("incomplete certificate dependency identity".into());
            }
        }
        let mut missing = Vec::new();
        let mut rigorous = true;
        let mut inspect = |name: &str, bound: &Option<Bound>| -> Result<f64> {
            match bound {
                Some(bound) => {
                    if !bound.rigorous()? {
                        rigorous = false;
                        missing.push(format!("{name}:proof_not_independently_verified"));
                    }
                    Ok(bound.money)
                }
                None => {
                    rigorous = false;
                    missing.push(name.into());
                    Ok(0.0)
                }
            }
        };
        let mut delta = inspect("terminal", &self.terminal)?;
        for (i, error) in self.operators.iter().enumerate() {
            delta += inspect(&format!("operator:{i}"), error)?;
        }
        let eta = inspect("policy_suboptimality", &self.policy_suboptimality)?;
        let scope = inspect("scope_gap", &self.scope_gap)?;
        let path_err = inspect("path_error", &self.path_error)?;
        let tail = inspect("event_tail", &self.event_tail)?;
        if self
            .maximum_stages
            .is_none_or(|n| n == 0 || n != self.operators.len())
        {
            rigorous = false;
            missing.push("finite_pathwise_stage_contract".into());
        }
        for (name, argument) in [
            ("nonexpansive_argument", &self.nonexpansive_argument),
            (
                "implementable_policy_argument",
                &self.implementable_policy_argument,
            ),
        ] {
            if argument
                .as_ref()
                .is_none_or(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
            {
                rigorous = false;
                missing.push(name.into());
            }
        }
        // Pathwise accumulated operator error along the finite Bellman path.
        delta += path_err + tail;
        let regret = 2.0 * delta + eta + scope;
        if !delta.is_finite() || !regret.is_finite() {
            return Err("control certificate arithmetic overflow".into());
        }
        Ok(Certificate {
            contract_hash: super::controller::fingerprint(self)?,
            value_error: if rigorous { Some(delta) } else { None },
            path_error: if rigorous { Some(path_err) } else { None },
            lifted_policy_regret: if rigorous { Some(regret) } else { None },
            rigorous,
            missing,
            expires_ns: self.expires_ns,
        })
    }
}
