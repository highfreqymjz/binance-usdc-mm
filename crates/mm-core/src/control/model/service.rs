//! Conditional ordinary-service allocation learned from actual order steps.
//! S | c ~ Binomial(V, p_c) is the declared exchangeable-lot allocation
//! approximation. V is the public ordinary quantity. Front-of-queue Keep
//! exposures identify F=min(S,Q), including zeros and right censoring at Q.
//! Applying this service before FIFO at other queue positions assumes that
//! allocation is independent of queue position within the same condition.
//! Conditions retain side, distance and quantities. The fitted allocation
//! is applied to each public price mark under the explicit approximation
//! that allocation is independent of that mark given these conditions.
//! No fitted row applies outside its observed condition.

use crate::Result;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceCondition {
    pub side: usize,
    pub distance_ticks: i64,
    pub order_lots: u64,
    pub ordinary_lots: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServiceRow {
    pub condition: ServiceCondition,
    pub allocation_probability: f64,
    pub observations: u64,
    pub censored: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalServiceLaw {
    pub rows: Vec<ServiceRow>,
}

impl ConditionalServiceLaw {
    pub fn validate(&self) -> Result<()> {
        if self.rows.windows(2).any(|rows| rows[0].condition >= rows[1].condition)
            || self.rows.iter().any(|row| row.condition.side > 1
                || row.condition.order_lots == 0 || row.condition.ordinary_lots == 0
                || row.condition.ordinary_lots > (1u64 << 53)
                || !row.allocation_probability.is_finite()
                || !(0.0..=1.0).contains(&row.allocation_probability)
                || row.observations == 0 || row.censored > row.observations)
        {
            return Err("invalid conditional service law".into());
        }
        Ok(())
    }

    pub fn probability(&self, condition: ServiceCondition) -> Option<f64> {
        self.rows.binary_search_by_key(&condition, |row| row.condition).ok()
            .map(|index| self.rows[index].allocation_probability)
    }
}

/// Mean of Binomial(n,p) conditional on lower <= S <= upper. Recurrences
/// start at the interval's modal term, keeping every intermediate weight
/// at most one. Exact observations require no distribution allocation.
/// The caller admits the full interval traversal before fitting.
pub fn truncated_service_mean(n: u64, p: f64, lower: u64, upper: u64) -> f64 {
    if lower == upper || p <= 0.0 { return lower as f64; }
    if p >= 1.0 { return upper as f64; }
    let mode = (((n as f64 + 1.0) * p).floor() as u64).clamp(lower, upper);
    let mut mass = 1.0;
    let mut moment = mode as f64;
    let mut weight = 1.0;
    for k in mode..upper {
        weight *= (n - k) as f64 * p / ((k + 1) as f64 * (1.0 - p));
        mass += weight;
        moment += weight * (k + 1) as f64;
    }
    weight = 1.0;
    for k in (lower + 1..=mode).rev() {
        weight *= k as f64 * (1.0 - p) / ((n - k + 1) as f64 * p);
        mass += weight;
        moment += weight * (k - 1) as f64;
    }
    moment / mass
}

/// Entire finite support, normalized from the mode. Resource admission is
/// the caller's responsibility. No probability tail is intentionally cut.
pub(crate) fn service_distribution(n: u64, p: f64) -> Result<Vec<(u64, f64)>> {
    let count = usize::try_from(n).ok().and_then(|n| n.checked_add(1))
        .ok_or("conditional service support overflow")?;
    if !(p.is_finite() && (0.0..=1.0).contains(&p)) || n > (1u64 << 53) {
        return Err("invalid service distribution".into());
    }
    if p == 0.0 { return Ok(vec![(0, 1.0)]); }
    if p == 1.0 { return Ok(vec![(n, 1.0)]); }
    let mut weights = Vec::new();
    weights.try_reserve_exact(count).map_err(|_| "solver resource exhausted: service distribution")?;
    weights.resize(count, 0.0);
    let mode = (((n as f64 + 1.0) * p).floor() as u64).min(n);
    weights[mode as usize] = 1.0;
    for k in mode..n {
        weights[k as usize + 1] = weights[k as usize] * (n - k) as f64 * p / ((k + 1) as f64 * (1.0 - p));
    }
    for k in (1..=mode).rev() {
        weights[k as usize - 1] = weights[k as usize] * k as f64 * (1.0 - p) / ((n - k + 1) as f64 * p);
    }
    let total: f64 = weights.iter().sum();
    Ok(weights.into_iter().enumerate().filter(|(_, mass)| *mass > 0.0)
        .map(|(lots, mass)| (lots as u64, mass / total)).collect())
}
