//! Conditional ordinary-service allocation learned from actual order steps.
//! S | c ~ Binomial(V, p_c) is the declared exchangeable-lot allocation
//! approximation. V is the public ordinary quantity. Front-of-queue Keep
//! exposures identify F=min(S,Q), including zeros and right censoring at Q.
//! Applying this service before FIFO at other queue positions assumes that
//! allocation is independent of queue position within the same condition.
//! Conditions retain side, distance and quantities. The fitted allocation
//! is applied to each public price mark under the explicit approximation
//! that allocation is independent of that mark given these conditions.
//! The parent law of every condition is one (maintainer decision
//! 2026-12-09), layered structural prior → public evidence → private row:
//! * the structural prior p = 1 (`PUBLIC_FIFO_ALLOCATION`). Its source is the
//!   venue's matching rule: Binance USDⓈ-M futures match by price-time
//!   priority, so an ordinary print at a price executes against the
//!   displayed queue at that price from the front. The non-displayed retail
//!   price-improvement (RPI) orders are not in the ordinary quantity `nq`;
//! * the public evidence shrunk toward it (`PublicServiceLaw`, learned by
//!   `joint::service_base::PublicServiceLearner` from identified prints at
//!   the touch): p̃ = (s + S)/(s + N) where the shrinkage strength s is
//!   identified, else the prior;
//! * the private row where one exists at exactly its condition.
//!
//! p = 1 is a structural prior, not a claim that public aggregate service
//! is the own order's service (R4 §3; SYSTEM_INVARIANTS: own effective
//! service is a conditional distribution calibrated on real order
//! lifecycles): the queue position uncertainty is carried by the FIFO belief
//! π_A, and departures by the public and private layers. It does not apply
//! to an own order still in flight or not yet effective (the kernel's order
//! state), nor across an aggregate-trade window that spans the effect of an
//! own cancel or amend (the old generation can still fill before it).
//!
//! Current state: a private row is the censored-binomial maximum-likelihood
//! fit of the private calibration (`learner::service`), published only when
//! it is identified (p̂ inside (0, 1), converged, positive observed
//! information, more likely than each boundary the observations allow) and
//! not frozen by its budget; an unidentified or frozen cohort publishes no
//! row and gives way to the parent law. A published row replaces the parent
//! at its own condition; it is not shrunk toward it.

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
    /// The public layer of the parent law; None before the public learner
    /// published one.
    pub public: Option<PublicServiceLaw>,
}

/// The public layer of the service allocation (`joint::service_base`):
/// per (resting side, ordinary lots) at the touch, the discounted served
/// and ordinary lots S, N of the identified prints and their time blocks,
/// and the shared shrinkage strength s toward the structural prior. p̃ =
/// (s·1 + S)/(s + N) is a shrinkage estimate with prior mean 1 in
/// pseudo-count form; it is not a conjugate posterior (a Beta prior with
/// mean 1 is a point mass). s is None until a block with served < ordinary
/// identified it: the structural prior applies everywhere until then.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicServiceLaw {
    pub strength: Option<f64>,
    pub cells: Vec<PublicServiceCell>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicServiceCell {
    pub side: usize,
    pub ordinary_lots: u64,
    pub served: f64,
    pub ordinary: f64,
    /// The effective number of independent blocks, N²/Σρ²N_b² (the block is
    /// the unit of evidence; unequal or discounted blocks count less).
    pub effective_blocks: f64,
}

impl PublicServiceLaw {
    pub fn validate(&self) -> Result<()> {
        if self.strength.is_some_and(|s| !(s.is_finite() && s > 0.0))
            || self.cells.windows(2).any(|pair| (pair[0].side, pair[0].ordinary_lots) >= (pair[1].side, pair[1].ordinary_lots))
            || self.cells.iter().any(|cell| cell.side > 1 || cell.ordinary_lots == 0
                || !(cell.ordinary.is_finite() && cell.ordinary > 0.0)
                || !(cell.served.is_finite() && cell.served >= 0.0 && cell.served <= cell.ordinary * (1.0 + 4.0 * f64::EPSILON))
                || !(cell.effective_blocks.is_finite() && cell.effective_blocks > 0.0))
        {
            return Err("invalid public service law".into());
        }
        Ok(())
    }

    /// p̃ of the cell at (side, ordinary lots), the prior 1 without a cell
    /// or an identified strength.
    fn share(&self, side: usize, ordinary_lots: u64) -> f64 {
        self.probability(ServiceCondition { side, distance_ticks: 0, order_lots: 1, ordinary_lots })
            .unwrap_or(PUBLIC_FIFO_ALLOCATION)
    }

    /// Whether the later public layer `later` refutes this installed one at
    /// `confidence` (the evidence-driven refresh of the published model):
    /// a strength identified only in `later` refutes it; otherwise, over the
    /// cells of either layer, Σ (p̃_later − p̃_installed)² / v with
    /// v = p̃_later (1 − p̃_later) / B_later, B the cell's effective blocks
    /// (the block, not the lot, is the unit of evidence), is compared with
    /// the χ² quantile at `confidence` on as many degrees as cells tested
    /// (one joint test, no per-cell correction). A cell whose later p̃ has no
    /// variance (p̃ = 1, or no blocks) refutes when the two differ beyond
    /// the relative f64 resolution of the shares (4ε of the larger, the
    /// rounding of their few operations). Without any cell to test nothing
    /// is refuted.
    pub fn refuted_by(&self, later: &Self, confidence: f64) -> Result<bool> {
        match (self.strength, later.strength) {
            (None, None) => return Ok(false),
            (None, Some(_)) => return Ok(true),
            _ => {}
        }
        let mut keys: Vec<(usize, u64)> = self.cells.iter().chain(&later.cells)
            .map(|cell| (cell.side, cell.ordinary_lots)).collect();
        keys.sort_unstable();
        keys.dedup();
        let (mut statistic, mut degrees) = (0.0, 0usize);
        for (side, lots) in keys {
            let (installed, current) = (self.share(side, lots), later.share(side, lots));
            let blocks = later.cells.iter().find(|cell| (cell.side, cell.ordinary_lots) == (side, lots))
                .map_or(0.0, |cell| cell.effective_blocks);
            let variance = current * (1.0 - current) / blocks;
            if variance.is_finite() && variance > 0.0 {
                statistic += (current - installed).powi(2) / variance;
                degrees += 1;
            } else if (current - installed).abs() > 4.0 * f64::EPSILON * current.abs().max(installed.abs()) {
                return Ok(true);
            }
        }
        Ok(degrees > 0 && statistic > crate::joint::statistics::chi_squared_quantile(confidence, degrees)?)
    }

    /// p̃ at the condition's side and ordinary lots, distance 0 only; None
    /// where the public layer does not apply (no identified strength, no
    /// cell, off the touch).
    pub fn probability(&self, condition: ServiceCondition) -> Option<f64> {
        let strength = self.strength?;
        if condition.distance_ticks != 0 {
            return None;
        }
        let index = self.cells.binary_search_by_key(&(condition.side, condition.ordinary_lots),
            |cell| (cell.side, cell.ordinary_lots)).ok()?;
        let cell = &self.cells[index];
        Some(((strength + cell.served) / (strength + cell.ordinary)).min(1.0))
    }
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
        if let Some(public) = &self.public {
            public.validate()?;
        }
        Ok(())
    }

    /// The fitted row at exactly this condition, if any.
    pub fn probability(&self, condition: ServiceCondition) -> Option<f64> {
        self.rows.binary_search_by_key(&condition, |row| row.condition).ok()
            .map(|index| self.rows[index].allocation_probability)
    }

    /// The ordinary lots at which a print at (`side`, `distance_ticks`) on an
    /// order of `order_lots` has an allocation probability of its own (a
    /// private row at that condition, or a public cell of the side at the
    /// touch), ascending: at every other quantity `allocation_probability`
    /// is the structural prior `PUBLIC_FIFO_ALLOCATION`.
    pub fn allocated_quantities(&self, side: usize, distance_ticks: i64, order_lots: u64) -> Vec<u64> {
        let mut quantities: Vec<u64> = self.rows.iter()
            .filter(|row| (row.condition.side, row.condition.distance_ticks, row.condition.order_lots) == (side, distance_ticks, order_lots))
            .map(|row| row.condition.ordinary_lots)
            .chain(self.public.as_ref().filter(|public| public.strength.is_some() && distance_ticks == 0)
                .into_iter().flat_map(|public| public.cells.iter().filter(|cell| cell.side == side).map(|cell| cell.ordinary_lots)))
            .collect();
        quantities.sort_unstable();
        quantities.dedup();
        quantities
    }

    /// The allocation probability the production law uses: the private row
    /// at exactly this condition where one exists, else the public layer
    /// (`PublicServiceLaw::probability`) where it applies, else the
    /// structural prior `PUBLIC_FIFO_ALLOCATION`.
    pub fn allocation_probability(&self, condition: ServiceCondition) -> f64 {
        self.probability(condition)
            .or_else(|| self.public.as_ref().and_then(|public| public.probability(condition)))
            .unwrap_or(PUBLIC_FIFO_ALLOCATION)
    }
}

/// The structural prior of the allocation of an ordinary print's lots to
/// the displayed FIFO queue at its price: price-time priority executes every
/// ordinary lot against that queue from the front.
pub const PUBLIC_FIFO_ALLOCATION: f64 = 1.0;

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
/// the caller's responsibility (`work` records an allocation the allocator
/// refuses). No probability tail is intentionally cut.
pub(crate) fn service_distribution(n: u64, p: f64, work: &mut dyn crate::control::inventory::SolverWork) -> Result<Vec<(u64, f64)>> {
    let count = usize::try_from(n).ok().and_then(|n| n.checked_add(1))
        .ok_or("conditional service support overflow")?;
    if !(p.is_finite() && (0.0..=1.0).contains(&p)) || n > (1u64 << 53) {
        return Err("invalid service distribution".into());
    }
    if p == 0.0 { return Ok(vec![(0, 1.0)]); }
    if p == 1.0 { return Ok(vec![(n, 1.0)]); }
    let mut weights = Vec::new();
    weights.try_reserve_exact(count)
        .map_err(|_| crate::control::inventory::allocation_refused(work, "solver resource exhausted: service distribution"))?;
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

#[cfg(test)]
mod tests {
    use super::*;

    /// No private row is no gate: the parent law applies — the public layer
    /// where its strength is identified and it has a cell, else the
    /// structural prior; a private row applies at its own condition only.
    #[test]
    fn the_parent_law_is_layered() {
        let condition = ServiceCondition { side: 0, distance_ticks: 0, order_lots: 2, ordinary_lots: 5 };
        let cell = PublicServiceCell { side: 0, ordinary_lots: 5, served: 6.0, ordinary: 10.0, effective_blocks: 3.0 };
        let mut law = ConditionalServiceLaw::default();
        assert_eq!(law.allocation_probability(condition), PUBLIC_FIFO_ALLOCATION);
        law.public = Some(PublicServiceLaw { strength: None, cells: vec![cell.clone()] });
        assert_eq!(law.allocation_probability(condition), PUBLIC_FIFO_ALLOCATION);
        law.public = Some(PublicServiceLaw { strength: Some(2.0), cells: vec![cell] });
        assert!((law.allocation_probability(condition) - 8.0 / 12.0).abs() < 1e-15);
        assert_eq!(law.allocation_probability(ServiceCondition { distance_ticks: 1, ..condition }), PUBLIC_FIFO_ALLOCATION);
        // The installed layer stands against a later one inside its
        // confidence region and falls when the later share moves far.
        let installed = law.public.clone().unwrap();
        let near = PublicServiceLaw { strength: Some(2.0), cells: vec![PublicServiceCell {
            side: 0, ordinary_lots: 5, served: 6.1, ordinary: 10.0, effective_blocks: 3.0 }] };
        assert!(!installed.refuted_by(&near, 0.99).unwrap());
        let far = PublicServiceLaw { strength: Some(2.0), cells: vec![PublicServiceCell {
            side: 0, ordinary_lots: 5, served: 10.0, ordinary: 400.0, effective_blocks: 300.0 }] };
        assert!(installed.refuted_by(&far, 0.99).unwrap());
        let unidentified = PublicServiceLaw { strength: None, cells: Vec::new() };
        assert!(unidentified.refuted_by(&installed, 0.99).unwrap());
        assert!(!unidentified.refuted_by(&unidentified, 0.99).unwrap());
        law.rows = vec![ServiceRow { condition, allocation_probability: 0.7, observations: 3, censored: 0 }];
        assert_eq!(law.allocation_probability(condition), 0.7);
    }
}
