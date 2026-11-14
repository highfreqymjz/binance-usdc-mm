//! Shared market identity, stable semantic hashes and legal action compilation.
use crate::Result;
use serde::{Deserialize, Serialize};

pub fn fingerprint(value: &impl Serialize) -> Result<String> {
    use sha2::{Digest, Sha256};
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(value).map_err(|e| e.to_string())?)
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub venue: String,
    pub account: String,
    pub instrument: String,
    pub settlement_currency: String,
    pub rules_version: u64,
    pub model_version: u64,
    pub mandate_version: u64,
}
impl Identity {
    /// Strategy parameter versions do not change exchange/account/rule facts.
    pub fn same_market_rules(&self, other: &Self) -> bool {
        self.venue == other.venue
            && self.account == other.account
            && self.instrument == other.instrument
            && self.settlement_currency == other.settlement_currency
            && self.rules_version == other.rules_version
            && self.mandate_version == other.mandate_version
    }
    pub fn validate(&self) -> Result<()> {
        if [
            &self.venue,
            &self.account,
            &self.instrument,
            &self.settlement_currency,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
        {
            return Err("incomplete core market identity".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Candidate {
    pub id: String,
    pub plan: super::control::Plan,
}

pub fn compile_candidates(
    domain: &super::mpc::Domain,
    maximum_points: usize,
) -> Result<Vec<Candidate>> {
    let axes = domain.axes()?;
    if maximum_points == 0 {
        return Err("missing candidate compilation capacity".into());
    }
    let mut count = 1usize;
    for axis in &axes {
        let width = usize::try_from(i128::from(axis.upper) - i128::from(axis.lower) + 1)
            .map_err(|_| "integer action cardinality overflow")?;
        count = count
            .checked_mul(width)
            .ok_or("integer action cardinality overflow")?;
        if count > maximum_points {
            return Err("candidate compilation capacity exceeded".into());
        }
    }
    let mut candidates = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for index in 0..count {
        let mut digits = index;
        let point = axes
            .iter()
            .map(|axis| {
                let width = usize::try_from(i128::from(axis.upper) - i128::from(axis.lower) + 1)
                    .map_err(|_| "integer action cardinality overflow")?;
                let value = i128::from(axis.lower) + (digits % width) as i128;
                digits /= width;
                i64::try_from(value).map_err(|_| "integer candidate overflow".into())
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(plan) = domain.compile(&point)? {
            let id = fingerprint(&plan)?;
            if seen.insert(id.clone()) {
                candidates.push(Candidate { id, plan });
            }
        }
    }
    Ok(candidates)
}
