//! Observed service by side and ordinary size. Score each completed stay
//! against earlier observations, then update its discounted sufficient statistics.
use crate::Result;
use crate::control::model::{PublicServiceCell, PublicServiceLaw, ServicePath};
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
    pub distance_ticks: i64,
    /// The resting best, ticks.
    pub price_ticks: i64,
    pub ordinary_lots: u64,
    pub served_lots: u64,
}

impl ServiceObservation {
    /// From the raw touch quantities (atoms) of the node; None for a print
    /// without ordinary lots.
    pub fn from_touch(
        receive_ns: u64,
        resting_side: usize,
        price_ticks: i64,
        distance_ticks: i64,
        ordinary_lots: i64,
        touch_before_atoms: i64,
        touch_after_atoms: i64,
        lot_atoms: i64,
    ) -> Result<Option<Self>> {
        if resting_side > 1
            || distance_ticks < 0
            || lot_atoms <= 0
            || touch_before_atoms < 0
            || touch_after_atoms < 0
        {
            return Err("invalid identified service".into());
        }
        let Ok(ordinary) = u64::try_from(ordinary_lots) else {
            return Err("negative ordinary lots".into());
        };
        if ordinary == 0 {
            return Ok(None);
        }
        if touch_before_atoms % lot_atoms != 0 || touch_after_atoms % lot_atoms != 0 {
            return Err("nonintegral observed service".into());
        }
        let fall = ((touch_before_atoms - touch_after_atoms).max(0) / lot_atoms) as u64;
        Ok(Some(Self {
            receive_ns,
            resting_side,
            price_ticks,
            distance_ticks,
            ordinary_lots: ordinary,
            served_lots: fall.min(ordinary),
        }))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OpenBlock {
    distance_ticks: i64,
    price_ticks: i64,
    /// (ordinary lots of the print, Σ served, Σ ordinary) by print size.
    sizes: Vec<(u64, u64, u64)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cell {
    distance_ticks: i64,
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
    // No half-observed spell crosses a checkpoint or a source break.
    #[serde(skip)]
    start: Option<(u64, [i64; 2], Option<[i64;2]>)>,
    #[serde(skip)]
    sizes: Vec<(u64,[i64;2])>,
    #[serde(skip)]
    volume: std::collections::BTreeMap<(usize, i64), Vec<(u64, i64)>>,
    #[serde(skip)]
    waiting: Vec<ServicePath>,
    paths: Vec<ServicePath>,
    open: [Option<OpenBlock>; 2],
    cells: Vec<Cell>,
    forgetting: ForgettingRate,
    clock_ns: Option<u64>,
    scored_blocks: u64,
    unscorable_blocks: u64,
    /// Open blocks dropped by a stream break.
    dropped_blocks: u64,
    /// Blocks or cells refused memory.
    refused_blocks: u64,
    /// Cells without representable exposure.
    evicted_cells: u64,
    forward_log_score: f64,
}

/// The learner's counters, for the public learner's status.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct PublicServiceStatus {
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
        if side > 1
            || observation.distance_ticks < 0
            || observation.ordinary_lots == 0
            || observation.served_lots > observation.ordinary_lots
        {
            return Err("invalid resting side".into());
        }
        if self.open[side].as_ref().is_some_and(|block| {
            block.price_ticks != observation.price_ticks
                || block.distance_ticks != observation.distance_ticks
        }) {
            self.close(side, observation.receive_ns)?;
        }
        let block = self.open[side].get_or_insert_with(|| OpenBlock {
            distance_ticks: observation.distance_ticks,
            price_ticks: observation.price_ticks,
            sizes: Vec::new(),
        });
        match block
            .sizes
            .binary_search_by_key(&observation.ordinary_lots, |entry| entry.0)
        {
            Ok(index) => {
                let entry = &mut block.sizes[index];
                entry.1 = entry
                    .1
                    .checked_add(observation.served_lots)
                    .ok_or("service count overflow")?;
                entry.2 = entry
                    .2
                    .checked_add(observation.ordinary_lots)
                    .ok_or("service count overflow")?;
            }
            Err(index) => {
                if block.sizes.try_reserve(1).is_err() {
                    self.open[side] = None;
                    self.refused_blocks += 1;
                    return Ok(());
                }
                block.sizes.insert(
                    index,
                    (
                        observation.ordinary_lots,
                        observation.served_lots,
                        observation.ordinary_lots,
                    ),
                );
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
        if self.open[side]
            .as_ref()
            .is_some_and(|block| block.price_ticks == price_ticks)
        {
            return Ok(());
        }
        self.close(side, now_ns)
    }

    /// A break of the trade or quote stream: the open blocks may have missed
    /// prints and are dropped unscored, never closed.
    pub fn break_path(&mut self) {
        self.start = None;
        self.volume.clear();
        self.sizes.clear();
        self.waiting.clear();
    }

    pub fn print(&mut self, ms: u64, side: usize, price: i64, lots: i64) -> Result<()> {
        let Some((start, best, _)) = self.start else {
            return Ok(());
        };
        if side > 1 || price <= 0 || lots <= 0 || ms <= start {
            self.break_path();
            return Ok(());
        }
        let distance = if side == 0 {
            best[0] - price
        } else {
            price - best[1]
        };
        if distance < 0 {
            // A better print cannot be attributed to the old queue.
            self.break_path();
            return Ok(());
        }
        let v = self.volume.entry((side, distance)).or_default();
        if v.last().is_some_and(|x| x.0 > ms - start) || v.try_reserve(1).is_err() {
            self.refused_blocks += 1;
            self.break_path();
        } else {
            v.push((ms - start, lots));
        }
        Ok(())
    }

    pub fn move_book(&mut self, ms: u64, best: [i64; 2], shown:Option<[i64;2]>, now_ns: u64) -> Result<()> {
        if best[0] <= 0 || best[1] <= best[0] {
            return Err("invalid price spell".into());
        }
        let old = self.start;
        if old.is_some_and(|(t, prior, _)| t > ms || (t==ms && prior!=best)) {
            self.interrupt();
            return Ok(());
        }
        if let Some((start,prior,_))=old && prior==best {
            if let Some(depth)=shown {
                if self.sizes.try_reserve(1).is_err() { self.break_path(); return Ok(()); }
                self.sizes.push((ms-start,depth));
            } else { self.break_path(); }
            return Ok(());
        }
        for s in 0..2 {
            if old.is_none_or(|(_, b, _)| b[s] != best[s]) {
                self.best_moved(s, best[s], now_ns)?;
            }
        }
        self.start = Some((ms, best, shown));
        let Some((start, prior, depth)) = old else {
            return Ok(());
        };
        let jump = (best[0] - prior[0])
            .checked_add(best[1] - prior[1])
            .ok_or("price jump overflow")?;
        self.discount_to(now_ns);
        // Anchor every completed spell, including intervals with no
        // ordinary service on either side. Other levels are sparse.
        self.volume.entry((0, 0)).or_default();
        if self.paths.try_reserve(self.waiting.len()).is_err()
            || self.waiting.try_reserve(self.volume.len()).is_err()
        {
            self.refused_blocks += 1;
            self.break_path();
            return Ok(());
        }
        // Display support is [start,end). A quantity update followed by
        // a move in the same exchange millisecond cannot provide an entry
        // before that move. Terminal prints still carry timing ambiguity.
        let duration=ms-start;
        if self.sizes.last().is_some_and(|x|x.0>duration) ||
            self.sizes.windows(2).any(|w|w[0].0>w[1].0) {
            self.break_path();
            return Err("nonchronological display within price spell".into());
        }
        self.sizes.truncate(self.sizes.partition_point(|x|x.0<duration));
        for mut path in self.waiting.drain(..) {
            path.continuation_ms = ms - start;
            path.continuation_twice = jump;
            self.paths.push(path);
        }
        for ((side, distance), prints) in std::mem::take(&mut self.volume) {
            if prints.last().is_some_and(|x| x.0 > ms - start) {
                self.break_path();
                return Err("service beyond price spell".into());
            }
            self.waiting.push(ServicePath {
                start_ms: start,
                best:prior, shown:depth,
                sizes:if (side,distance)==(0,0){std::mem::take(&mut self.sizes)}else{Vec::new()},
                continuation_ms: 0,
                side,
                distance,
                duration_ms: ms - start,
                prints,
                jump_twice: jump,
                continuation_twice: 0,
                weight: 1.,
            });
        }
        Ok(())
    }

    pub fn interrupt(&mut self) {
        self.break_path();
        for block in &mut self.open {
            if block.take().is_some() {
                self.dropped_blocks += 1;
            }
        }
    }

    pub fn status(&self) -> PublicServiceStatus {
        PublicServiceStatus {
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
            self.paths.retain_mut(|p| {
                p.weight *= rho;
                p.weight > 0.
            });
            for cell in &mut self.cells {
                cell.served.discount(rho, seconds);
                cell.ordinary.discount(rho, seconds);
                cell.squared *= rho * rho;
            }
        }
        self.clock_ns = Some(now_ns);
    }

    fn cell_index(
        &self,
        side: usize,
        distance: i64,
        lots: u64,
    ) -> std::result::Result<usize, usize> {
        self.cells
            .binary_search_by_key(&(side, distance, lots), |cell| {
                (cell.side, cell.distance_ticks, cell.ordinary_lots)
            })
    }

    /// Close the open block of `side` at `now_ns`: score it once, learn the discount rate,
    /// then add its data and remove expired cells.
    fn close(&mut self, side: usize, now_ns: u64) -> Result<()> {
        let Some(block) = self.open[side].take() else {
            return Ok(());
        };
        self.discount_to(now_ns);
        // (S_k, N_k, S, N, ∂S, ∂N) of the block's sizes at their cells.
        let mut terms = Vec::new();
        if terms.try_reserve(block.sizes.len()).is_err() {
            self.refused_blocks += 1;
            return Ok(());
        }
        for &(lots, served, ordinary) in &block.sizes {
            let (big_s, big_n, d_s, d_n) = match self.cell_index(side, block.distance_ticks, lots) {
                Ok(index) => {
                    let cell = &self.cells[index];
                    (
                        cell.served.value,
                        cell.ordinary.value,
                        cell.served.d_value,
                        cell.ordinary.d_value,
                    )
                }
                Err(_) => (0.0, 0.0, 0.0, 0.0),
            };
            terms.push((served as f64, ordinary as f64, big_s, big_n, d_s, d_n));
        }
        self.score(&terms, now_ns);
        // Add the block's data, reserving each new cell first.
        for &(lots, served, ordinary) in &block.sizes {
            let index = match self.cell_index(side, block.distance_ticks, lots) {
                Ok(index) => index,
                Err(index) => {
                    if self.cells.try_reserve(1).is_err() {
                        self.refused_blocks += 1;
                        continue;
                    }
                    self.cells.insert(
                        index,
                        Cell {
                            side,
                            distance_ticks: block.distance_ticks,
                            ordinary_lots: lots,
                            served: Discounted::default(),
                            ordinary: Discounted::default(),
                            squared: 0.0,
                        },
                    );
                    index
                }
            };
            let cell = &mut self.cells[index];
            cell.served.add(served as f64);
            cell.ordinary.add(ordinary as f64);
            cell.squared += (ordinary as f64).powi(2);
        }
        let before = self.cells.len();
        let mut retained = Discounted::default();
        self.cells.retain(|cell| {
            if cell.ordinary.value <= 0. || cell.squared <= 0. {
                return false;
            }
            retained.value += cell.ordinary.value;
            retained.d_value += cell.ordinary.d_value;
            true
        });
        self.evicted_cells += (before - self.cells.len()) as u64;
        if retained.value > 0. {
            self.forgetting
                .register(SHARED, MEMBER, now_ns, retained, retained.value);
        }
        Ok(())
    }

    fn score(&mut self, terms: &[(f64, f64, f64, f64, f64, f64)], now_ns: u64) {
        let mut lots = 0.0;
        let mut score = 0.;
        let mut gradient_eta = 0.;
        let mut information_eta = 0.;
        for &(s_k, n_k, big_s, big_n, d_s, d_n) in terms {
            lots += n_k;
            if big_n <= 0. {
                self.unscorable_blocks += 1;
                return;
            }
            let p = big_s / big_n;
            let q = 1. - p;
            if (n_k > s_k && !(q > 0.0)) || (s_k > 0.0 && !(p > 0.0)) {
                self.unscorable_blocks += 1;
                return;
            }
            score += if s_k > 0.0 { s_k * p.ln() } else { 0.0 }
                + if n_k > s_k { (n_k - s_k) * q.ln() } else { 0.0 };
            let dp_deta = (d_s - p * d_n) / big_n;
            let dl_dp = if s_k > 0.0 { s_k / p } else { 0.0 }
                - if n_k > s_k { (n_k - s_k) / q } else { 0.0 };
            gradient_eta -= dl_dp * dp_deta;
            if p > 0.0 && q > 0.0 {
                information_eta += n_k * dp_deta * dp_deta / (p * q);
            }
        }
        let (score, gradient_eta, information_eta) =
            (score / lots, gradient_eta / lots, information_eta / lots);
        if ![score, gradient_eta, information_eta]
            .iter()
            .all(|v| v.is_finite())
        {
            self.unscorable_blocks += 1;
            return;
        }
        self.forward_log_score += score;
        self.scored_blocks += 1;
        let loss_at = |shift: f64| -> f64 {
            let mut total = 0.0;
            for &(s_k, n_k, big_s, big_n, d_s, d_n) in terms {
                let n = big_n + shift * d_n;
                let p = (big_s + shift * d_s) / n;
                if n <= 0. || !(0.0..=1.0).contains(&p) {
                    return f64::INFINITY;
                }
                let q = 1. - p;
                let served = if s_k > 0.0 { s_k * p.ln() } else { 0.0 };
                let short = if n_k > s_k { (n_k - s_k) * q.ln() } else { 0.0 };
                total -= served + short;
            }
            let loss = total / lots;
            if loss.is_finite() {
                loss
            } else {
                f64::INFINITY
            }
        };
        let loss = |delta: f64| if delta == 0.0 { -score } else { loss_at(delta) };
        self.forgetting.learn(
            MEMBER,
            now_ns,
            [
                Some(CandidateLabel {
                    gradient: gradient_eta,
                    information: information_eta,
                    loss: &loss,
                }),
                None,
                None,
            ],
        );
    }

    pub fn law(&self) -> PublicServiceLaw {
        PublicServiceLaw {
            paths: self.paths.clone().into(),
            cells: self
                .cells
                .iter()
                .filter(|cell| cell.ordinary.value > 0.0 && cell.squared > 0.0)
                .map(|cell| PublicServiceCell {
                    side: cell.side,
                    distance_ticks: cell.distance_ticks,
                    ordinary_lots: cell.ordinary_lots,
                    served: cell.served.value.min(cell.ordinary.value),
                    ordinary: cell.ordinary.value,
                    effective_blocks: super::statistics::kish_size(
                        cell.ordinary.value,
                        cell.squared,
                    ),
                })
                .collect(),
        }
    }
}

#[test]
fn price_spell_requires_following_move_and_never_bridges_a_gap() {
    let mut x = PublicServiceLearner::default();
    x.move_book(10, [100, 101], Some([5,6]), 1).unwrap();
    for ms in 11..=14 {
        x.print(ms, 0, 100, 30).unwrap();
    }
    x.move_book(14, [99, 100], Some([5,6]), 2).unwrap();
    assert!(x.law().paths.is_empty());
    x.move_book(15, [100, 101], Some([5,6]), 3).unwrap();
    let model = x.law();
    model.validate().unwrap();
    let p = &model.paths[0];
    assert_eq!(p.prints, [(1, 30), (2, 30), (3, 30), (4, 30)]);
    assert_eq!((p.jump_twice, p.continuation_twice), (-2, 2));
    x.print(16, 0, 100, 50).unwrap();
    x.move_book(17, [99, 100], Some([5,6]), 4).unwrap();
    x.interrupt();
    x.move_book(20, [98, 99], Some([5,6]), 5).unwrap();
    let law = x.law();
    law.validate().unwrap();
    assert_eq!(law.paths.len(), 2);
    assert_eq!(law.paths[0].continuation_ms, 1);
    assert!(law.paths[1].prints.is_empty());
    assert_eq!(law.paths[1].start_ms, 14);
}

#[test]
fn same_ms_sizes_survive_publication_and_never_leak_across_breaks() {
    let mut x = PublicServiceLearner::default();
    for (t,b,n) in [(10,100,2),(10,100,3),(11,100,5),(11,100,1),(12,99,2),(13,100,2)] {
        x.move_book(t,[b,101],Some([n,2]),t*1_000_000).unwrap();
    }
    let law=x.law();
    law.validate().unwrap();
    assert_eq!(law.paths[0].sizes,[(0,[3,2]),(1,[5,2]),(1,[1,2])]);
    x.move_book(14,[100,101],Some([7,2]),14_000_000).unwrap();
    x.interrupt();
    for (t,b) in [(15,99),(16,100),(17,99)] {
        x.move_book(t,[b,101],Some([1,2]),t*1_000_000).unwrap();
    }
    assert!(x.law().paths.last().unwrap().sizes.is_empty());
}

#[test]
fn boundary_display_is_not_an_entry_but_terminal_volume_is_recorded() {
    let mut law=PublicServiceLearner::default();
    law.move_book(10,[100,101],Some([5,6]),1).unwrap();
    law.move_book(11,[100,101],Some([4,6]),2).unwrap();
    law.move_book(12,[100,101],Some([1,6]),3).unwrap();
    law.print(12,0,100,3).unwrap();
    law.move_book(12,[99,100],Some([2,5]),4).unwrap();
    law.move_book(13,[98,99],Some([2,4]),5).unwrap();
    let observed=law.law();
    observed.validate().unwrap();
    assert_eq!(observed.paths[0].sizes,[(1,[4,6])]);
    assert_eq!(observed.paths[0].prints,[(2,3)]);
}

#[cfg(test)]
impl PublicServiceLearner {
    pub(crate) fn retain_recent_spells(&mut self, count: usize) {
        let keep = self.paths.chunk_by(|a,b| a.start_ms == b.start_ms)
            .rev().take(count).map(|group| group.len()).sum::<usize>();
        self.paths.drain(..self.paths.len()-keep);
    }
}
