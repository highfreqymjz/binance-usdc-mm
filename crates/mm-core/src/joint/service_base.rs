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
//! one price: it closes when a print on that side arrives at another best.
//! The block, not the print or the lot, is the unit of evidence: each
//! block's score is its per-lot mean log score.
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
//! under the cells' statistics: ℓ = [S_b ln p̃ + (N_b − S_b) ln(1 − p̃)]/N_b.
//! A cell with p̃ = 1 (no shortfall retained) cannot score a shortfall
//! block (ℓ = −∞ for every s) and does not inform s: it is counted
//! unscorable. With p = p̃, ∂p/∂u = s(N − S)/(s + N)², the gradient of the
//! loss −ℓ is −(S_b/p − (N_b − S_b)/(1 − p))/N_b · ∂p/∂u and its Fisher
//! curvature (∂p/∂u)²/(p(1 − p)). u takes a Gauss–Newton step with
//! backtracking (`learning::trust_region_step`) within the radius
//! 1/√I_u, I_u the discounted Fisher information of u: one standard error
//! of u, the range the local quadratic of the score supports.
//!
//! Forgetting: S, N and the block counts are `learning::Discounted` with
//! the block's own η (`learning::ForgettingRate`, one member: the retained
//! ordinary lots, retained ratio N/s), learned from the same forward losses
//! through ∂p/∂η = (∂S (s + N) − (s + S) ∂N)/(s + N)².
use crate::Result;
use crate::control::model::{PublicServiceCell, PublicServiceLaw};
use crate::learning::{Discounted, ForgettingRate};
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
    blocks: Discounted,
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
    pub scored_blocks: u64,
    pub unscorable_blocks: u64,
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
            Err(index) => block.sizes.insert(index, (observation.ordinary_lots, observation.served_lots, observation.ordinary_lots)),
        }
        Ok(())
    }

    /// A break in the trade or quote coverage: the open blocks may have
    /// missed prints and are dropped unscored, never closed.
    pub fn interrupt(&mut self) {
        self.open = [None, None];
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
        // η is held within what the member needs before it discounts.
        self.forgetting.project(MEMBER, now_ns);
        let rho = self.forgetting.rho(seconds);
        if rho.is_finite() {
            for cell in &mut self.cells {
                cell.served.discount(rho, seconds);
                cell.ordinary.discount(rho, seconds);
                cell.blocks.discount(rho, seconds);
            }
            self.strength_information *= rho;
        }
        self.clock_ns = Some(now_ns);
    }

    /// Close the open block of `side` at `now_ns`: score it, learn s and η,
    /// then add its data.
    fn close(&mut self, side: usize, now_ns: u64) -> Result<()> {
        let Some(block) = self.open[side].take() else { return Ok(()) };
        self.discount_to(now_ns);
        let (mut gradient_u, mut information_u, mut gradient_eta, mut information_eta) = (0.0, 0.0, 0.0, 0.0);
        // (S_b, N_b, S, N, ∂S, ∂N) of each scorable size, for the losses.
        let mut scored = Vec::new();
        for &(lots, served, ordinary) in &block.sizes {
            let index = match self.cells.binary_search_by_key(&(side, lots), |cell| (cell.side, cell.ordinary_lots)) {
                Ok(index) => index,
                Err(index) => {
                    self.cells.insert(index, Cell {
                        side, ordinary_lots: lots, served: Discounted::default(),
                        ordinary: Discounted::default(), blocks: Discounted::default(),
                    });
                    index
                }
            };
            let cell = &self.cells[index];
            let (s_b, n_b) = (served as f64, ordinary as f64);
            match self.log_strength {
                Some(u) if cell.ordinary.value > cell.served.value => {
                    let s = u.exp();
                    let (big_s, big_n) = (cell.served.value, cell.ordinary.value);
                    let p = (s + big_s) / (s + big_n);
                    let score = block_score(p, s_b, n_b);
                    self.forward_log_score += score;
                    self.scored_blocks += 1;
                    let dl_dp = (s_b / p - (n_b - s_b) / (1.0 - p)) / n_b;
                    let dp_du = s * (big_n - big_s) / (s + big_n).powi(2);
                    let dp_deta = (cell.served.d_value * (s + big_n) - (s + big_s) * cell.ordinary.d_value) / (s + big_n).powi(2);
                    let fisher = 1.0 / (p * (1.0 - p));
                    gradient_u -= dl_dp * dp_du;
                    information_u += dp_du * dp_du * fisher;
                    gradient_eta -= dl_dp * dp_deta;
                    information_eta += dp_deta * dp_deta * fisher;
                    scored.push((s_b, n_b, big_s, big_n, cell.served.d_value, cell.ordinary.d_value));
                }
                _ => self.unscorable_blocks += 1,
            }
        }
        if let Some(u) = self.log_strength
            && !scored.is_empty()
        {
            let loss_at = |s: f64, shift_eta: f64| -> f64 {
                scored.iter().map(|&(s_b, n_b, big_s, big_n, d_s, d_n)| {
                    let (big_s, big_n) = (big_s + shift_eta * d_s, big_n + shift_eta * d_n);
                    -block_score(((s + big_s) / (s + big_n)).min(1.0), s_b, n_b)
                }).sum()
            };
            let s = u.exp();
            self.forgetting.learn(MEMBER, now_ns, gradient_eta, information_eta, |delta| loss_at(s, delta));
            self.strength_information += information_u;
            if self.strength_information > 0.0 {
                let radius = 1.0 / self.strength_information.sqrt();
                if let crate::learning::Step::Moved(next) = crate::learning::trust_region_step(
                    u, gradient_u, self.strength_information, radius, (f64::NEG_INFINITY, f64::INFINITY),
                    |delta| loss_at((u + delta).exp(), 0.0),
                ) {
                    self.log_strength = Some(next);
                }
            }
        }
        for &(lots, served, ordinary) in &block.sizes {
            let index = self.cells.binary_search_by_key(&(side, lots), |cell| (cell.side, cell.ordinary_lots))
                .map_err(|_| "service cell lost")?;
            let cell = &mut self.cells[index];
            cell.served.add(served as f64);
            cell.ordinary.add(ordinary as f64);
            cell.blocks.add(1.0);
            if self.log_strength.is_none() && cell.served.value < cell.ordinary.value {
                self.log_strength = Some(cell.ordinary.value.ln());
            }
        }
        // The block's one member for η: its retained ordinary lots and
        // their ratio to the prior strength s (what the shrinkage needs to
        // stay informed by data rather than by the prior).
        if let Some(u) = self.log_strength {
            let retained = self.cells.iter().fold(Discounted::default(), |mut total, cell| {
                total.value += cell.ordinary.value;
                total.d_value += cell.ordinary.d_value;
                total
            });
            self.forgetting.register(MEMBER, now_ns, retained, retained.value / u.exp());
        }
        Ok(())
    }

    /// The published law: the closed blocks' cells and the strength.
    pub fn law(&self) -> PublicServiceLaw {
        PublicServiceLaw {
            strength: self.log_strength.map(f64::exp),
            cells: self.cells.iter().filter(|cell| cell.ordinary.value > 0.0 && cell.blocks.value > 0.0)
                .map(|cell| PublicServiceCell {
                    side: cell.side,
                    ordinary_lots: cell.ordinary_lots,
                    served: cell.served.value.min(cell.ordinary.value),
                    ordinary: cell.ordinary.value,
                    blocks: cell.blocks.value,
                })
                .collect(),
        }
    }
}

/// Per-lot mean log score of a block of `n` ordinary lots, `s` served,
/// under the share p (0 ln 0 = 0).
fn block_score(p: f64, s: f64, n: f64) -> f64 {
    let served = if s > 0.0 { s * p.ln() } else { 0.0 };
    let short = if n > s { (n - s) * (1.0 - p).ln() } else { 0.0 };
    (served + short) / n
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
        assert_eq!((cell.served, cell.ordinary, cell.blocks), (7.0, 8.0, 3.0));
        assert_eq!(law.strength, Some(8.0));
        assert_eq!(learner.unscorable_blocks, 3);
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
