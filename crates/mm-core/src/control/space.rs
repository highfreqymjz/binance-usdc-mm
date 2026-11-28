//! The sparse discrete reduced state of the relative value (final design
//! §8.3, first version): legal inventory on a grid, the covered BTCUSDC
//! market state in evidence-backed bins, and the own-execution summary of
//! each side. The grid, bins and class edges are published with the
//! snapshot; every representative coordinate carries the count of real
//! observations it was estimated from.
use super::interval::Interval;
use crate::Result;
use serde::{Deserialize, Serialize};

/// Inventory grid `q_i = (i − half_points) · step_lots`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InventoryAxis {
    pub step_lots: i64,
    pub half_points: usize,
}
impl InventoryAxis {
    pub fn validate(&self) -> Result<()> {
        if self.step_lots <= 0 || self.half_points == 0 {
            return Err("invalid inventory axis".into());
        }
        Ok(())
    }
    pub fn count(&self) -> usize {
        2 * self.half_points + 1
    }
    pub fn lots_at(&self, index: usize) -> i64 {
        (index as i64 - self.half_points as i64) * self.step_lots
    }
    pub fn maximum_lots(&self) -> i64 {
        self.half_points as i64 * self.step_lots
    }
    /// The grid cell holding `lots` and the weight of its upper point.
    pub fn position(&self, lots: i64) -> Result<(usize, f64)> {
        let max = self.maximum_lots();
        if lots < -max || lots > max {
            return Err("inventory outside the relative value grid".into());
        }
        let shifted = lots + max;
        let lower = (shifted / self.step_lots) as usize;
        let remainder = shifted % self.step_lots;
        if lower + 1 >= self.count() {
            return Ok((self.count() - 2, 1.0));
        }
        Ok((lower, remainder as f64 / self.step_lots as f64))
    }
}

/// Interior bin edges, ascending; `edges.len() + 1` bins.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bins {
    pub edges: Vec<f64>,
}
impl Bins {
    pub fn validate(&self) -> Result<()> {
        if self.edges.iter().any(|e| !e.is_finite()) || self.edges.windows(2).any(|w| w[0] >= w[1]) {
            return Err("bin edges must be finite and ascending".into());
        }
        Ok(())
    }
    pub fn count(&self) -> usize {
        self.edges.len() + 1
    }
    pub fn bin(&self, value: f64) -> Result<usize> {
        if !value.is_finite() {
            return Err("non-finite bin coordinate".into());
        }
        Ok(self.edges.partition_point(|edge| *edge <= value))
    }
    pub fn support(&self, values: Interval) -> Result<std::ops::RangeInclusive<usize>> {
        values.validate()?;
        Ok(self.bin(values.lower)?..=self.bin(values.upper)?)
    }
}

/// Own-execution classes of one side: 0 no resting order; 1..=K an order
/// at the external touch with a feasible queue-ahead position in
/// bucket k−1 of `ahead_edges_lots`; K+1 an order resting behind the touch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueueClasses {
    pub ahead_edges_lots: Vec<i64>,
    /// Representative lots ahead for each at-touch bucket (len = edges + 1).
    pub representative_ahead_lots: Vec<i64>,
    /// Representative remaining lots of a resting order in the chain.
    pub representative_order_lots: i64,
}
impl QueueClasses {
    pub fn validate(&self) -> Result<()> {
        if self.ahead_edges_lots.windows(2).any(|w| w[0] >= w[1])
            || self.ahead_edges_lots.first().is_some_and(|e| *e <= 0)
            || self.representative_ahead_lots.len() != self.ahead_edges_lots.len() + 1
            || self.representative_ahead_lots.iter().any(|a| *a < 0)
            || self.representative_order_lots <= 0
        {
            return Err("invalid queue classes".into());
        }
        Ok(())
    }
    pub fn count(&self) -> usize {
        self.representative_ahead_lots.len() + 2
    }
    pub const NONE: usize = 0;
    pub fn behind(&self) -> usize {
        self.count() - 1
    }
    pub fn at_touch(&self, ahead_lots: f64) -> usize {
        1 + self.ahead_edges_lots.partition_point(|edge| (*edge as f64) <= ahead_lots)
    }
    /// Representative lots ahead of an at-touch class, None otherwise.
    pub fn ahead_of(&self, class: usize) -> Option<i64> {
        (class >= 1 && class < self.behind())
            .then(|| self.representative_ahead_lots[class - 1])
    }
}

/// Evidence-backed representative coordinates of one market bin.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketRepresentative {
    /// Hawkes memory coordinates h[channel][basis] realizing the bin's rates.
    pub memory_h: Vec<Vec<f64>>,
    /// Baseline covariates in `MarketLaw::features` order.
    pub features: Vec<f64>,
    pub spread_ticks: i64,
    /// Official mark of the representative, ticks.
    pub mark_ticks: i64,
    /// External displayed lots at the best bid (0) and ask (1).
    pub depth_lots: [i64; 2],
    pub next_gap_ticks: [i64; 2],
    pub next_depth_lots: [i64; 2],
    /// Conditional mark variance rate in the bin, ticks²/s.
    pub mark_variance_ticks2_per_second: Interval,
    /// Real observations the representative was estimated from.
    pub observations: u64,
}
impl MarketRepresentative {
    pub fn validate(&self) -> Result<()> {
        if self.memory_h.iter().flatten().any(|h| !h.is_finite() || *h < 0.0)
            || self.features.iter().any(|f| !f.is_finite())
            || self.spread_ticks <= 0
            || self.mark_ticks <= 0
            || self.depth_lots.iter().any(|d| *d < 0)
            || self.next_gap_ticks.iter().any(|g| *g <= 0)
            || self.next_depth_lots.iter().any(|d| *d < 0)
        {
            return Err("invalid market representative".into());
        }
        self.mark_variance_ticks2_per_second.validate()?;
        if self.mark_variance_ticks2_per_second.lower < 0.0 {
            return Err("negative mark variance rate".into());
        }
        Ok(())
    }
}

/// The reduced state space of one snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StateSpace {
    pub inventory: InventoryAxis,
    pub imbalance: Bins,
    /// Bins of the buy-aggressor and sell-aggressor intensities, 1/s.
    pub buy_rate: Bins,
    pub sell_rate: Bins,
    /// Bins of the external spread in ticks.
    pub spread: Bins,
    pub queue: QueueClasses,
    /// Sorted joint bin coordinates parallel to representatives. Empty only
    /// for legacy dense snapshots read from the journal.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observed_market_bins: Vec<MarketBins>,
    /// One per market bin, in `market_index` order.
    pub representatives: Vec<MarketRepresentative>,
    /// The review horizon of one step (s): a step ends by it at the latest.
    pub review_seconds: f64,
    /// Remaining-time grid (s, ascending from 0) of the terminal correction.
    pub terminal_grid_seconds: Vec<f64>,
}

/// A reduced state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReducedState {
    pub inventory: usize,
    pub market: usize,
    pub bid_class: usize,
    pub ask_class: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketBins {
    pub imbalance: usize,
    pub buy_rate: usize,
    pub sell_rate: usize,
    pub spread: usize,
}

impl StateSpace {
    pub fn validate(&self) -> Result<()> {
        self.inventory.validate()?;
        self.imbalance.validate()?;
        self.buy_rate.validate()?;
        self.sell_rate.validate()?;
        self.spread.validate()?;
        self.queue.validate()?;
        if self.representatives.len() != self.market_count() {
            return Err("market representatives do not cover the bins".into());
        }
        if self.observed_market_bins.windows(2).any(|pair| pair[0] >= pair[1])
            || self.observed_market_bins.iter().any(|bin| {
                bin.imbalance >= self.imbalance.count()
                    || bin.buy_rate >= self.buy_rate.count()
                    || bin.sell_rate >= self.sell_rate.count()
                    || bin.spread >= self.spread.count()
            })
            || (!self.observed_market_bins.is_empty()
                && self.representatives.iter().any(|cell| cell.observations == 0))
        {
            return Err("invalid observed joint market bins".into());
        }
        for representative in &self.representatives {
            representative.validate()?;
        }
        if !self.review_seconds.is_finite()
            || self.review_seconds <= 0.0
            || self.terminal_grid_seconds.first() != Some(&0.0)
            || self
                .terminal_grid_seconds
                .windows(2)
                .any(|w| !w[1].is_finite() || w[0] >= w[1])
        {
            return Err("invalid review horizon or terminal grid".into());
        }
        if self.count() == 0 || self.count() > 1 << 26 {
            return Err("reduced state space size unsupported".into());
        }
        Ok(())
    }
    pub fn market_count(&self) -> usize {
        if !self.observed_market_bins.is_empty() {
            return self.observed_market_bins.len();
        }
        self.imbalance.count() * self.buy_rate.count() * self.sell_rate.count() * self.spread.count()
    }
    pub fn count(&self) -> usize {
        self.inventory.count() * self.market_count() * self.queue.count() * self.queue.count()
    }
    pub fn market_index(&self, imbalance: f64, buy_rate: f64, sell_rate: f64, spread_ticks: i64) -> Result<usize> {
        self.market_index_from_bins(MarketBins {
            imbalance: self.imbalance.bin(imbalance)?,
            buy_rate: self.buy_rate.bin(buy_rate)?,
            sell_rate: self.sell_rate.bin(sell_rate)?,
            spread: self.spread.bin(spread_ticks as f64)?,
        })
    }
    pub fn market_index_from_bins(&self, bin: MarketBins) -> Result<usize> {
        if !self.observed_market_bins.is_empty() {
            return self.observed_market_bins.binary_search(&bin)
                .map_err(|_| format!("joint market bin {bin:?} has no observed support"));
        }
        Ok(((bin.imbalance * self.buy_rate.count() + bin.buy_rate)
            * self.sell_rate.count() + bin.sell_rate) * self.spread.count() + bin.spread)
    }
    pub fn market_bins(&self, market: usize) -> MarketBins {
        if !self.observed_market_bins.is_empty() {
            return self.observed_market_bins[market];
        }
        let p = market % self.spread.count();
        let rest = market / self.spread.count();
        let s = rest % self.sell_rate.count();
        let rest = rest / self.sell_rate.count();
        let b = rest % self.buy_rate.count();
        let i = rest / self.buy_rate.count();
        MarketBins { imbalance: i, buy_rate: b, sell_rate: s, spread: p }
    }
    pub fn index(&self, state: &ReducedState) -> Result<usize> {
        let classes = self.queue.count();
        if state.inventory >= self.inventory.count()
            || state.market >= self.market_count()
            || state.bid_class >= classes
            || state.ask_class >= classes
        {
            return Err("reduced state outside the space".into());
        }
        Ok(((state.inventory * self.market_count() + state.market) * classes + state.bid_class)
            * classes
            + state.ask_class)
    }
    pub fn decode(&self, index: usize) -> ReducedState {
        let classes = self.queue.count();
        let ask_class = index % classes;
        let rest = index / classes;
        let bid_class = rest % classes;
        let rest = rest / classes;
        let market = rest % self.market_count();
        let inventory = rest / self.market_count();
        ReducedState {
            inventory,
            market,
            bid_class,
            ask_class,
        }
    }
    /// The class of one side's resting orders: the best-priced resting own
    /// order decides (at the external touch, or behind it).
    pub fn classify(
        &self,
        side: i8,
        touch_ticks: i64,
        orders: impl IntoIterator<Item = (i64, Interval)>,
    ) -> std::ops::RangeInclusive<usize> {
        let mut best: Option<(i64, Interval)> = None;
        for (price, ahead) in orders {
            let better = match best {
                None => true,
                Some((p, _)) => (side > 0 && price > p) || (side < 0 && price < p),
            };
            if better {
                best = Some((price, ahead));
            } else if let Some((p, current)) = best.as_mut()
                && price == *p
            {
                *current = Interval {
                    lower: current.lower.min(ahead.lower),
                    upper: current.upper.min(ahead.upper),
                };
            }
        }
        match best {
            None => QueueClasses::NONE..=QueueClasses::NONE,
            Some((price, ahead)) => {
                let at_touch = (side > 0 && price >= touch_ticks) || (side < 0 && price <= touch_ticks);
                if at_touch {
                    self.queue.at_touch(ahead.lower)..=self.queue.at_touch(ahead.upper)
                } else {
                    self.queue.behind()..=self.queue.behind()
                }
            }
        }
    }
    /// The grid cell of `remaining_seconds` in the terminal grid and the
    /// weight of its upper point; beyond the grid, the last point.
    pub fn terminal_position(&self, remaining_seconds: f64) -> Result<(usize, f64)> {
        if !remaining_seconds.is_finite() || remaining_seconds < 0.0 {
            return Err("invalid remaining time".into());
        }
        let grid = &self.terminal_grid_seconds;
        let upper = grid.partition_point(|t| *t <= remaining_seconds);
        if upper >= grid.len() {
            return Ok((grid.len() - 1, 0.0));
        }
        if upper == 0 {
            return Ok((0, 0.0));
        }
        let (t0, t1) = (grid[upper - 1], grid[upper]);
        Ok((upper - 1, (remaining_seconds - t0) / (t1 - t0)))
    }
}
