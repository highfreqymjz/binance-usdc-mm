//! The public layer of the own-service allocation (final design §3 FIFO;
//! maintainer decision 2026-12-09: structural prior → public evidence →
//! private row), learned from identified prints at the touch.
//!
//! Observation: an aggregate print that alone formed its quote node at the
//! resting best, the best unchanged, with the resting touch quantity seen
//! before and after the node (`official_mark::IdentifiedService`). Its
//! served lots are min(nq, max(0, fall of the resting touch quantity) /
//! lot): the ordinary lots the displayed queue lost; within the node
//! additions mask service and cancellations look like it (the declared
//! confounding), and the fall is floored to whole lots (an understatement).
//!
//! Dependence: prints that consume the same displayed queue are not
//! independent. A time block is one stay of the resting best on a side at
//! one price: it closes when that side's best moves (`best_moved`) or a
//! print on that side arrives at another best. A break of the trade or
//! quote stream (`interrupt`) drops the open blocks unscored: prints may
//! have been missed inside them. The block, not the print, the size or the
//! lot, is the unit of evidence: each block contributes one score, its
//! per-lot mean over all its print sizes.
//!
//! Estimate, per (resting side, ordinary lots) cell with discounted served
//! and ordinary lots S, N of its closed blocks:
//!
//! ```text
//!   p̃ = (s·1 + S) / (s + N)
//! ```
//!
//! the shrinkage of the empirical share toward the structural prior 1 in
//! pseudo-count form. It is not a conjugate posterior: a Beta prior with
//! mean 1 is a point mass, under which any block with served < ordinary has
//! no posterior. s, one strength shared by the cells, is identified only
//! once a retained block had served < ordinary (before that every s gives
//! p̃ = 1 and the same score): until then the published law has no strength
//! and the structural prior applies. s starts at the retained ordinary lots
//! of the cell that identified it (the prior then weighs as much as the
//! data it is set against) and moves on u = ln s by the forward score.
//!
//! Forward score: each closed block, before its data is added, is scored
//! under the cells' statistics, with p = (s + S)/(s + N) and the shortfall
//! share q = (N − S)/(s + N) computed directly (1 − p rounds to 0 once s
//! dwarfs N − S): ℓ = Σ_k [S_k ln p_k + (N_k − S_k) ln q_k] / Σ_k N_k over
//! the block's sizes k. A block with a shortfall at a cell whose q is 0 (no
//! shortfall retained, or below f64 resolution) has ℓ = −∞ for every s and
//! does not inform s: it is counted unscorable, as is any block whose score
//! or derivatives are not finite. With ∂p/∂u = s q/(s + N) = −∂q/∂u, the
//! loss −ℓ has gradient −Σ_k (S_k/p_k − (N_k − S_k)/q_k) ∂p_k/∂u / Σ N_k and
//! Fisher curvature Σ_k N_k (∂p_k/∂u)²/(p_k q_k) / Σ N_k. u takes a Gauss–Newton step with
//! backtracking (`learning::trust_region_step`) within the radius
//! 1/√I_u, I_u the accumulated Fisher information of u: one standard error
//! of u, the range the local quadratic of the score supports. I_u is not
//! discounted by η: s is a slow hyper-parameter whose curvature must pool
//! more labels than the memory it shrinks (as for `ForgettingRate`); a
//! discounted I_u lets the radius grow without bound where the score is
//! flat in u. u is held to [ln(ε·min N), ln(max N/ε)] over the cells, the
//! range in which f64 still resolves p̃ between the data and the prior.
//!
//! Forgetting: S, N and the block counts are `learning::Discounted` with
//! the block's own η (`learning::ForgettingRate`, one member: the retained
//! ordinary lots, its retained ratio the least N_c/s over the cells, so η
//! rises only while every cell still outweighs the prior), learned from the
//! same forward losses through ∂p/∂η = (∂S (s + N) − (s + S) ∂N)/(s + N)².
//!
//! Size: a cell whose retained ordinary lots fall to N ≤ ε·s (ε the f64
//! resolution) publishes p̃ = 1 to the resolution of f64, the prior itself,
//! and is evicted; a new cell or block entry reserves its memory first and
//! a refusal drops the block unscored (`refused_blocks`).
use crate::Result;
use crate::control::model::{PublicServiceCell, PublicServiceLaw};
use crate::learning::{CandidateLabel, Discounted, ForgettingRate, SHARED};
use serde::{Deserialize, Serialize};

/// The block's one η member (`learning::ForgettingRate`): its retained
/// ordinary lots.
const MEMBER: u64 = 0;

/// One identified print, in lots.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ServiceObservation {
    pub receive_ns: u64,
    /// 0 the bids (a seller), 1 the asks (a buyer).
    pub resting_side: usize,
    /// The resting best, ticks.
    pub price_ticks: i64,
    pub ordinary_lots: u64,
    pub served_lots: u64,
}

impl ServiceObservation {
    /// From the raw touch quantities (atoms) of the node; None for a print
    /// without ordinary lots.
    pub fn from_touch(
        receive_ns: u64, resting_side: usize, price_ticks: i64, ordinary_lots: i64,
        touch_before_atoms: i64, touch_after_atoms: i64, lot_atoms: i64,
    ) -> Result<Option<Self>> {
        if resting_side > 1 || lot_atoms <= 0 || touch_before_atoms < 0 || touch_after_atoms < 0 {
            return Err("invalid identified service".into());
        }
        let Ok(ordinary) = u64::try_from(ordinary_lots) else { return Err("negative ordinary lots".into()) };
        if ordinary == 0 {
            return Ok(None);
        }
        let fall = u64::try_from((touch_before_atoms - touch_after_atoms).max(0) / lot_atoms).unwrap_or(0);
        Ok(Some(Self { receive_ns, resting_side, price_ticks, ordinary_lots: ordinary, served_lots: fall.min(ordinary) }))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenBlock {
    price_ticks: i64,
    /// (ordinary lots of the print, Σ served, Σ ordinary) by print size.
    sizes: Vec<(u64, u64, u64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cell {
    side: usize,
    ordinary_lots: u64,
    served: Discounted,
    ordinary: Discounted,
    /// Σ ρ² N_b², the squared ordinary lots of its blocks with the squared
    /// discount: N²/Σ ρ²N_b² is the effective number of blocks.
    squared: f64,
}

/// The learner of the public layer, kept by the public learner and
/// published as `PublicServiceLaw`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PublicServiceLearner {
    open: [Option<OpenBlock>; 2],
    cells: Vec<Cell>,
    /// u = ln s once identified.
    log_strength: Option<f64>,
    /// Discounted Fisher information of u.
    strength_information: f64,
    forgetting: ForgettingRate,
    clock_ns: Option<u64>,
    scored_blocks: u64,
    unscorable_blocks: u64,
    /// Open blocks dropped by a stream break.
    dropped_blocks: u64,
    /// Blocks or cells refused memory.
    refused_blocks: u64,
    /// Cells evicted because they stated only the prior.
    evicted_cells: u64,
    forward_log_score: f64,
}

/// The learner's counters, for the public learner's status.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct PublicServiceStatus {
    pub strength: Option<f64>,
    pub forgetting_per_second: f64,
    pub cells: usize,
    pub scored_blocks: u64,
    pub unscorable_blocks: u64,
    pub dropped_blocks: u64,
    pub refused_blocks: u64,
    pub evicted_cells: u64,
    pub forward_log_score: f64,
}

impl PublicServiceLearner {
    /// One identified print, in node order.
    pub fn observe(&mut self, observation: ServiceObservation) -> Result<()> {
        let side = observation.resting_side;
        if side > 1 {
            return Err("invalid resting side".into());
        }
        if self.open[side].as_ref().is_some_and(|block| block.price_ticks != observation.price_ticks) {
            self.close(side, observation.receive_ns)?;
        }
        let block = self.open[side].get_or_insert_with(|| OpenBlock { price_ticks: observation.price_ticks, sizes: Vec::new() });
        match block.sizes.binary_search_by_key(&observation.ordinary_lots, |entry| entry.0) {
            Ok(index) => {
                let entry = &mut block.sizes[index];
                entry.1 = entry.1.checked_add(observation.served_lots).ok_or("service count overflow")?;
                entry.2 = entry.2.checked_add(observation.ordinary_lots).ok_or("service count overflow")?;
            }
            Err(index) => {
                if block.sizes.try_reserve(1).is_err() {
                    self.open[side] = None;
                    self.refused_blocks += 1;
                    return Ok(());
                }
                block.sizes.insert(index, (observation.ordinary_lots, observation.served_lots, observation.ordinary_lots));
            }
        }
        Ok(())
    }

    /// The resting best of `side` moved to `price_ticks` at `now_ns`: the
    /// stay at another price ends (a move to the open block's own price is
    /// no end of that stay).
    pub fn best_moved(&mut self, side: usize, price_ticks: i64, now_ns: u64) -> Result<()> {
        if side > 1 {
            return Err("invalid resting side".into());
        }
        if self.open[side].as_ref().is_some_and(|block| block.price_ticks == price_ticks) {
            return Ok(());
        }
        self.close(side, now_ns)
    }

    /// A break of the trade or quote stream: the open blocks may have missed
    /// prints and are dropped unscored, never closed.
    pub fn interrupt(&mut self) {
        for block in &mut self.open {
            if block.take().is_some() {
                self.dropped_blocks += 1;
            }
        }
    }

    pub fn status(&self) -> PublicServiceStatus {
        PublicServiceStatus {
            strength: self.log_strength.map(f64::exp),
            forgetting_per_second: self.forgetting.per_second(SHARED),
            cells: self.cells.len(),
            scored_blocks: self.scored_blocks,
            unscorable_blocks: self.unscorable_blocks,
            dropped_blocks: self.dropped_blocks,
            refused_blocks: self.refused_blocks,
            evicted_cells: self.evicted_cells,
            forward_log_score: self.forward_log_score,
        }
    }

    fn discount_to(&mut self, now_ns: u64) {
        let Some(last) = self.clock_ns else {
            self.clock_ns = Some(now_ns);
            return;
        };
        if now_ns <= last {
            return;
        }
        let seconds = (now_ns - last) as f64 / 1e9;
        // η is held within what the member needs before it discounts. The
        // block has one member: no boundary to split at, so only its shared
        // candidate is kept.
        self.forgetting.project(SHARED, MEMBER, now_ns);
        let rho = self.forgetting.rho(SHARED, seconds);
        if rho.is_finite() {
            for cell in &mut self.cells {
                cell.served.discount(rho, seconds);
                cell.ordinary.discount(rho, seconds);
                cell.squared *= rho * rho;
            }
        }
        self.clock_ns = Some(now_ns);
    }

    fn cell_index(&self, side: usize, lots: u64) -> std::result::Result<usize, usize> {
        self.cells.binary_search_by_key(&(side, lots), |cell| (cell.side, cell.ordinary_lots))
    }

    /// Close the open block of `side` at `now_ns`: score it once, learn s
    /// and η, add its data, evict cells that only state the prior.
    fn close(&mut self, side: usize, now_ns: u64) -> Result<()> {
        let Some(block) = self.open[side].take() else { return Ok(()) };
        self.discount_to(now_ns);
        // (S_k, N_k, S, N, ∂S, ∂N) of the block's sizes at their cells.
        let mut terms = Vec::new();
        if terms.try_reserve(block.sizes.len()).is_err() {
            self.refused_blocks += 1;
            return Ok(());
        }
        for &(lots, served, ordinary) in &block.sizes {
            let (big_s, big_n, d_s, d_n) = match self.cell_index(side, lots) {
                Ok(index) => {
                    let cell = &self.cells[index];
                    (cell.served.value, cell.ordinary.value, cell.served.d_value, cell.ordinary.d_value)
                }
                Err(_) => (0.0, 0.0, 0.0, 0.0),
            };
            terms.push((served as f64, ordinary as f64, big_s, big_n, d_s, d_n));
        }
        if let Some(u) = self.log_strength {
            // The strength is held to the range f64 resolves at the cells it
            // is scored against before the step starts from it.
            let bounds = self.strength_bounds();
            let u = match bounds {
                Some((low, high)) => u.clamp(low, high),
                None => u,
            };
            self.log_strength = Some(u);
            self.score(&terms, u, bounds, now_ns);
        } else {
            self.unscorable_blocks += 1;
        }
        // Add the block's data, reserving each new cell first.
        for &(lots, served, ordinary) in &block.sizes {
            let index = match self.cell_index(side, lots) {
                Ok(index) => index,
                Err(index) => {
                    if self.cells.try_reserve(1).is_err() {
                        self.refused_blocks += 1;
                        continue;
                    }
                    self.cells.insert(index, Cell {
                        side, ordinary_lots: lots, served: Discounted::default(),
                        ordinary: Discounted::default(), squared: 0.0,
                    });
                    index
                }
            };
            let cell = &mut self.cells[index];
            cell.served.add(served as f64);
            cell.ordinary.add(ordinary as f64);
            cell.squared += (ordinary as f64).powi(2);
            if self.log_strength.is_none() && cell.served.value < cell.ordinary.value {
                self.log_strength = Some(cell.ordinary.value.ln());
            }
        }
        if let Some(u) = self.log_strength {
            let s = u.exp();
            // A cell with N ≤ ε·s publishes the prior to f64 resolution.
            let before = self.cells.len();
            let mut retained = Discounted::default();
            let mut ratio = f64::INFINITY;
            self.cells.retain(|cell| {
                let mass = cell.ordinary.value;
                if !(mass > f64::EPSILON * s) { return false; }
                retained.value += mass;
                retained.d_value += cell.ordinary.d_value;
                ratio = ratio.min(mass / s);
                true
            });
            self.evicted_cells += (before - self.cells.len()) as u64;
            self.forgetting.register(SHARED, MEMBER, now_ns, retained, if ratio.is_finite() { ratio } else { 0.0 });
        }
        Ok(())
    }

    /// [ln(ε·min N), ln(max N/ε)] over the retained cells, where f64 still
    /// resolves p̃ between the data and the prior; None without a cell.
    fn strength_bounds(&self) -> Option<(f64, f64)> {
        let (least, most) = self.cells.iter().map(|cell| cell.ordinary.value).filter(|n| *n > 0.0)
            .fold((f64::INFINITY, 0.0_f64), |(least, most), n| (least.min(n), most.max(n)));
        let bounds = ((f64::EPSILON * least).ln(), (most / f64::EPSILON).ln());
        (bounds.0.is_finite() && bounds.1.is_finite() && bounds.0 <= bounds.1).then_some(bounds)
    }

    /// The block's one forward score at u = ln s, and the s and η steps.
    fn score(&mut self, terms: &[(f64, f64, f64, f64, f64, f64)], u: f64, bounds: Option<(f64, f64)>, now_ns: u64) {
        let s = u.exp();
        let mut lots = 0.0;
        let shares = |s: f64, big_s: f64, big_n: f64| ((s + big_s) / (s + big_n), (big_n - big_s) / (s + big_n));
        let (mut score, mut gradient_u, mut information_u, mut gradient_eta, mut information_eta) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for &(s_k, n_k, big_s, big_n, d_s, d_n) in terms {
            lots += n_k;
            let (p, q) = shares(s, big_s, big_n);
            if (n_k > s_k && !(q > 0.0)) || (s_k > 0.0 && !(p > 0.0)) {
                self.unscorable_blocks += 1;
                return;
            }
            score += if s_k > 0.0 { s_k * p.ln() } else { 0.0 } + if n_k > s_k { (n_k - s_k) * q.ln() } else { 0.0 };
            let dp_du = s * q / (s + big_n);
            let dp_deta = (d_s * (s + big_n) - (s + big_s) * d_n) / (s + big_n).powi(2);
            let dl_dp = if s_k > 0.0 { s_k / p } else { 0.0 } - if n_k > s_k { (n_k - s_k) / q } else { 0.0 };
            gradient_u -= dl_dp * dp_du;
            gradient_eta -= dl_dp * dp_deta;
            if p > 0.0 && q > 0.0 {
                information_u += n_k * dp_du * dp_du / (p * q);
                information_eta += n_k * dp_deta * dp_deta / (p * q);
            }
        }
        let (score, gradient_u, information_u, gradient_eta, information_eta) =
            (score / lots, gradient_u / lots, information_u / lots, gradient_eta / lots, information_eta / lots);
        if ![score, gradient_u, information_u, gradient_eta, information_eta].iter().all(|value| value.is_finite()) {
            self.unscorable_blocks += 1;
            return;
        }
        self.forward_log_score += score;
        self.scored_blocks += 1;
        let loss_at = |s: f64, shift: f64| -> f64 {
            let mut total = 0.0;
            for &(s_k, n_k, big_s, big_n, d_s, d_n) in terms {
                let (p, q) = shares(s, big_s + shift * d_s, big_n + shift * d_n);
                let served = if s_k > 0.0 { s_k * p.ln() } else { 0.0 };
                let short = if n_k > s_k { (n_k - s_k) * q.ln() } else { 0.0 };
                total -= served + short;
            }
            let loss = total / lots;
            if loss.is_finite() { loss } else { f64::INFINITY }
        };
        // Both optimizers start at the same frozen block just scored.
        let loss = |delta: f64| if delta == 0.0 { -score } else { loss_at(s, delta) };
        self.forgetting.learn(MEMBER, now_ns, [
            Some(CandidateLabel { gradient: gradient_eta, information: information_eta, loss: &loss }),
            None,
            None,
        ]);
        self.strength_information += information_u;
        // u stays where f64 still resolves p̃ from the data and the prior:
        // s ≥ ε·min N (below it p̃ = S/N to f64) and s ≤ max N/ε (above it
        // p̃ = 1 to f64, the eviction rule).
        if self.strength_information > 0.0 && self.strength_information.is_finite()
            && let Some(bounds) = bounds
        {
            let radius = 1.0 / self.strength_information.sqrt();
            if let crate::learning::Step::Moved(next) = crate::learning::trust_region_step(
                u, gradient_u, self.strength_information, radius, bounds,
                |delta| if delta == 0.0 { -score } else { loss_at((u + delta).exp(), 0.0) },
            ) {
                let strength = next.exp();
                if !strength.is_finite() || strength <= 0.0 { return; }
                self.log_strength = Some(next);
            }
        }
    }

    /// The published law: the retained cells and the strength.
    pub fn law(&self) -> PublicServiceLaw {
        PublicServiceLaw {
            strength: self.log_strength.map(f64::exp),
            cells: self.cells.iter().filter(|cell| cell.ordinary.value > 0.0 && cell.squared > 0.0)
                .map(|cell| PublicServiceCell {
                    side: cell.side,
                    ordinary_lots: cell.ordinary_lots,
                    served: cell.served.value.min(cell.ordinary.value),
                    ordinary: cell.ordinary.value,
                    effective_blocks: super::statistics::kish_size(cell.ordinary.value, cell.squared),
                })
                .collect(),
        }
    }
}
