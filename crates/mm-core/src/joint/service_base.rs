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
    /// A strength is identified but no cell is retained: the published
    /// layer states the prior everywhere.
    pub only_prior: bool,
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
            only_prior: self.log_strength.is_some() && self.cells.is_empty(),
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
            let u = match self.strength_bounds() {
                Some((low, high)) => u.clamp(low, high),
                None => u,
            };
            self.log_strength = Some(u);
            self.score(&terms, u, now_ns);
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
            self.cells.retain(|cell| cell.ordinary.value > f64::EPSILON * s);
            self.evicted_cells += (before - self.cells.len()) as u64;
            let retained = self.cells.iter().fold(Discounted::default(), |mut total, cell| {
                total.value += cell.ordinary.value;
                total.d_value += cell.ordinary.d_value;
                total
            });
            let ratio = self.cells.iter().map(|cell| cell.ordinary.value / s).fold(f64::INFINITY, f64::min);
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
    fn score(&mut self, terms: &[(f64, f64, f64, f64, f64, f64)], u: f64, now_ns: u64) {
        let s = u.exp();
        let lots: f64 = terms.iter().map(|term| term.1).sum();
        let shares = |s: f64, big_s: f64, big_n: f64| ((s + big_s) / (s + big_n), (big_n - big_s) / (s + big_n));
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
        let (mut score, mut gradient_u, mut information_u, mut gradient_eta, mut information_eta) = (0.0, 0.0, 0.0, 0.0, 0.0);
        for &(s_k, n_k, big_s, big_n, d_s, d_n) in terms {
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
        let loss = |delta: f64| loss_at(s, delta);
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
            && let Some(bounds) = self.strength_bounds()
        {
            let radius = 1.0 / self.strength_information.sqrt();
            if let crate::learning::Step::Moved(next) = crate::learning::trust_region_step(
                u, gradient_u, self.strength_information, radius, bounds,
                |delta| loss_at((u + delta).exp(), 0.0),
            ) && next.exp().is_finite() && next.exp() > 0.0 {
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
                    effective_blocks: cell.ordinary.value.powi(2) / cell.squared,
                })
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn print(ns: u64, price: i64, ordinary: u64, served: u64) -> ServiceObservation {
        ServiceObservation { receive_ns: ns, resting_side: 0, price_ticks: price, ordinary_lots: ordinary, served_lots: served }
    }

    /// Blocks close on a new best; until a shortfall is retained the law has
    /// no strength (structural prior); the first shortfall identifies it at
    /// the cell's retained ordinary lots, and the published share is
    /// (s + S)/(s + N).
    #[test]
    fn the_strength_is_identified_by_a_shortfall_only() {
        let mut learner = PublicServiceLearner::default();
        learner.observe(print(1, 100, 2, 2)).unwrap();
        learner.observe(print(2, 100, 2, 2)).unwrap();
        learner.observe(print(3, 99, 2, 2)).unwrap(); // closes the 100 block
        assert_eq!(learner.law().strength, None);
        assert_eq!(learner.law().cells[0].ordinary, 4.0);
        learner.observe(print(4, 98, 2, 1)).unwrap(); // closes the 99 block
        learner.observe(print(5, 97, 2, 2)).unwrap(); // closes the shortfall block
        let law = learner.law();
        let cell = &law.cells[0];
        // Blocks of 4, 2 and 2 lots: 8²/(16 + 4 + 4) effective blocks.
        assert_eq!((cell.served, cell.ordinary), (7.0, 8.0));
        assert!((cell.effective_blocks - 64.0 / 24.0).abs() < 1e-15);
        // Stored as ln s: published exp(ln 8), equal to 8 within its rounding.
        assert!(law.strength.is_some_and(|strength| (strength - 8.0).abs() <= 8.0 * 4.0 * f64::EPSILON), "{:?}", law.strength);
        assert_eq!(learner.status().unscorable_blocks, 3);
    }

    /// A stream break drops the open block unscored; a move of the best
    /// closes it.
    #[test]
    fn breaks_drop_and_moves_close_the_open_block() {
        let mut learner = PublicServiceLearner::default();
        learner.observe(print(1, 100, 2, 1)).unwrap();
        learner.interrupt();
        learner.observe(print(2, 99, 2, 2)).unwrap(); // a new block, nothing closed
        assert!(learner.law().cells.is_empty());
        assert_eq!(learner.status().dropped_blocks, 1);
        learner.observe(print(3, 99, 2, 1)).unwrap();
        learner.best_moved(0, 0, 4).unwrap();
        let law = learner.law();
        assert_eq!((law.cells[0].served, law.cells[0].ordinary), (3.0, 4.0));
        assert_eq!(law.strength, Some(4.0));
    }

    /// B2: with s dwarfing N − S, 1 − p rounds to 0 but q = (N − S)/(s + N)
    /// does not; full and short blocks keep every statistic finite.
    #[test]
    fn a_huge_strength_keeps_the_scores_finite() {
        let mut learner = PublicServiceLearner::default();
        learner.observe(print(1, 100, 1, 0)).unwrap();
        learner.best_moved(0, 0, 2).unwrap();
        learner.log_strength = Some(40.0);
        learner.cells[0].served.value = 1e3;
        learner.cells[0].ordinary.value = 1e3 + 1.0;
        assert_eq!((40f64.exp() + 1e3) / (40f64.exp() + 1e3 + 1.0), 1.0);
        for (ns, served) in [(3, 1), (5, 0), (7, 1)] {
            learner.observe(print(ns, 100 + ns as i64, 1, served)).unwrap();
            learner.best_moved(0, 0, ns + 1).unwrap();
        }
        let status = learner.status();
        assert!(status.forward_log_score.is_finite() && learner.strength_information.is_finite());
        assert!(learner.log_strength.unwrap().is_finite());
        assert_eq!(status.scored_blocks, 3);
    }

    /// The forward score moves u toward the data: retained share ½ shrunk to
    /// ¾ by s = 100 and a block served at ½ lower s.
    #[test]
    fn the_strength_step_follows_the_forward_score() {
        let mut learner = PublicServiceLearner::default();
        learner.observe(print(1, 100, 10, 5)).unwrap();
        learner.best_moved(0, 0, 2).unwrap();
        learner.log_strength = Some(100f64.ln());
        learner.cells[0].served.value = 50.0;
        learner.cells[0].ordinary.value = 100.0;
        learner.observe(print(3, 101, 10, 5)).unwrap();
        learner.best_moved(0, 0, 4).unwrap();
        assert!(learner.log_strength.unwrap() < 100f64.ln());
    }

    /// B3: a long FIFO run, then a shortfall, then half-served blocks: the
    /// strength stays a finite positive number inside the f64 range of the
    /// cells, and the published law validates.
    #[test]
    fn the_strength_stays_in_the_resolvable_range() {
        let mut learner = PublicServiceLearner::default();
        let mut ns = 1;
        let mut block = |learner: &mut PublicServiceLearner, served: u64| {
            learner.observe(print(ns, ns as i64, 2, served)).unwrap();
            learner.best_moved(0, -1, ns + 1).unwrap();
            ns += 2;
        };
        for _ in 0..200 { block(&mut learner, 2); }
        block(&mut learner, 1);
        for _ in 0..200 { block(&mut learner, 1); }
        let law = learner.law();
        law.validate().unwrap();
        let s = law.strength.unwrap();
        let n = law.cells[0].ordinary;
        assert!(s.is_finite() && s >= f64::EPSILON * n && s <= n / f64::EPSILON, "{s} {n}");
    }

    /// H1: a strength outside the range its cells resolve is projected into
    /// it before the step; a cell that states only the prior under the
    /// strength is evicted and counted; with every cell gone the status
    /// reports that the layer states only the prior.
    #[test]
    fn the_strength_is_projected_and_eviction_is_reported() {
        let mut learner = PublicServiceLearner::default();
        learner.observe(print(1, 100, 2, 1)).unwrap();
        learner.best_moved(0, 0, 2).unwrap();
        learner.log_strength = Some(-1e6);
        learner.observe(print(3, 101, 2, 1)).unwrap();
        learner.best_moved(0, 0, 4).unwrap();
        let u = learner.log_strength.unwrap();
        assert!(u >= (f64::EPSILON * 2.0).ln() - 1e-9, "{u}");
        // A large cell on the asks lets s reach where the small bid cell
        // states only the prior: that cell is evicted, the other kept.
        learner.observe(ServiceObservation { receive_ns: 5, resting_side: 1, price_ticks: 200, ordinary_lots: 3, served_lots: 3 }).unwrap();
        learner.best_moved(1, 0, 6).unwrap();
        learner.cells.iter_mut().filter(|cell| cell.side == 1).for_each(|cell| cell.ordinary.value = 1e6);
        learner.log_strength = Some((1e6 / f64::EPSILON).ln() - 1e-6);
        learner.observe(ServiceObservation { receive_ns: 7, resting_side: 1, price_ticks: 201, ordinary_lots: 3, served_lots: 3 }).unwrap();
        learner.best_moved(1, 0, 8).unwrap();
        let status = learner.status();
        assert!(status.evicted_cells >= 1 && !status.only_prior);
        assert!(learner.cells.iter().all(|cell| cell.side == 1));
        // Every cell gone under an identified strength: only the prior.
        learner.cells.clear();
        assert!(learner.status().only_prior);
    }

    #[test]
    fn served_lots_come_from_the_touch_fall() {
        let observation = ServiceObservation::from_touch(1, 0, 100, 3, 50, 25, 10).unwrap().unwrap();
        assert_eq!(observation.served_lots, 2);
        let more = ServiceObservation::from_touch(1, 0, 100, 3, 80, 10, 10).unwrap().unwrap();
        assert_eq!(more.served_lots, 3);
        assert!(ServiceObservation::from_touch(1, 0, 100, 0, 80, 10, 10).unwrap().is_none());
    }
}
