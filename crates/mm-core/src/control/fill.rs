//! Conditional Maker execution at the shared public first-arrival boundary.
use super::{
    interval::{Interval, nominal_probabilities},
    kernel::{KernelOrder, TRADE_LOT_BOUNDARIES},
    market::Touch,
    model::{CommandQuote, MarketFeature, Watermark},
};
use crate::Result;
use serde::{Deserialize, Serialize};

pub const MAX_CALIBRATED_FILL_LOTS: i64 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillContext {
    pub quote: CommandQuote,
    pub spread_ticks: i64,
    pub ahead_band: u32,
    pub imbalance: i8,
    pub reference_imbalance: Option<i8>,
}

impl FillContext {
    pub fn new(
        touch: &Touch,
        order: &KernelOrder,
        features: &[MarketFeature],
        values: &[f64],
    ) -> Result<Self> {
        let (imbalance, reference_imbalance) = Self::market_bands(touch, features, values);
        Ok(Self {
            quote: CommandQuote::at_touch(order, touch)?,
            spread_ticks: touch.spread_ticks(),
            ahead_band: Self::ahead_band(order.ahead_lots.upper),
            imbalance,
            reference_imbalance,
        })
    }

    pub(super) fn market_bands(
        touch: &Touch,
        features: &[MarketFeature],
        values: &[f64],
    ) -> (i8, Option<i8>) {
        let direction = |value: f64| {
            if value > 0.25 {
                1
            } else if value < -0.25 {
                -1
            } else {
                0
            }
        };
        let depth: f64 = touch.depth_lots.iter().map(|&lots| lots as f64).sum();
        let imbalance = (touch.depth_lots[0] as f64 - touch.depth_lots[1] as f64) / depth.max(1.0);
        let reference_imbalance = features
            .iter()
            .position(|feature| *feature == MarketFeature::ReferenceImbalance)
            .and_then(|index| values.get(index).copied())
            .map(direction);
        (direction(imbalance), reference_imbalance)
    }

    pub(super) fn ahead_band(ahead_upper_lots: f64) -> u32 {
        (ahead_upper_lots.ceil() as u64).checked_ilog2().map_or(0, |band| band + 1)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillCellKey {
    pub context: FillContext,
    pub arrival_band: usize,
    pub end_ns: u64,
    pub trade_lot_band: usize,
}

impl FillCellKey {
    pub(super) fn for_trade(
        context: FillContext,
        lower_lots: i64,
        time_support_seconds: Interval,
    ) -> Result<Self> {
        use super::kernel::ARRIVAL_BOUNDARIES_NS;
        let start_ns = (time_support_seconds.lower * 1e9).round() as u64;
        let trade_lot_band = TRADE_LOT_BOUNDARIES.binary_search(&lower_lots)
            .map_err(|_| "aggregate lot band is outside the execution partition")?;
        Ok(Self {
            context,
            arrival_band: ARRIVAL_BOUNDARIES_NS.partition_point(|&edge| edge <= start_ns),
            end_ns: (time_support_seconds.upper * 1e9).round() as u64,
            trade_lot_band,
        })
    }

    pub fn maximum_lots(self) -> i64 {
        TRADE_LOT_BOUNDARIES
            .get(self.trade_lot_band + 1)
            .map_or(self.context.quote.remaining_lots, |next| {
                (next - 1).min(self.context.quote.remaining_lots)
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillOutcome {
    /// Conditional on the public row and the corresponding venue exposure.
    pub probability: Interval,
    /// Official Mark move at the step endpoint conditional on this lot count.
    /// Zero-lot branches still reprice inventory held at the origin.
    pub mark_move_ticks: Interval,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillCell {
    pub key: FillCellKey,
    /// Array index is the filled lots. Index zero includes unmatched prices.
    pub outcomes: Vec<FillOutcome>,
    /// Probability that an aggregate notification is at the quote price.
    pub price_match: Interval,
    /// Cumulative probabilities P(F >= k), stored for k = 1 through the
    /// largest supported fill.
    pub fill_tails: Vec<Interval>,
    pub trained_through: Watermark,
    pub first_scored_at: Watermark,
    pub scored_through: Watermark,
    pub valid_until_ns: u64,
    pub training_samples: u64,
    pub scored_samples: u64,
    pub censored_samples: u64,
    pub fill_brier: f64,
    pub lots_mse: f64,
    pub joint_mse: f64,
}

impl FillCell {
    /// Project the joint constraints on the shared FIFO tails onto each
    /// quantity atom. The public row's mass is independent of this projection.
    pub(super) fn outcomes_with_service(&self, tail_caps: &[f64]) -> Option<Vec<FillOutcome>> {
        let count = self.outcomes.len();
        let mut tails = Vec::with_capacity(count + 1);
        tails.push(Interval::point(1.0));
        for (index, tail) in self.fill_tails.iter().enumerate() {
            let upper = self.price_match.upper.min(tail_caps.get(index + 1).copied().unwrap_or(0.0));
            tails.push(tail.clamp(0.0, upper).ok()?);
        }
        tails.push(Interval::point(0.0));
        // T_k - T_{k+1} is the probability of exactly k lots. Each pass
        // propagates the feasible ranges across this chain in one direction.
        for (k, outcome) in self.outcomes.iter().enumerate().rev() {
            let implied = tails[k + 1].add(outcome.probability).ok()?;
            tails[k] = tails[k].clamp(implied.lower, implied.upper).ok()?;
        }
        for (k, outcome) in self.outcomes.iter().enumerate() {
            let implied = tails[k].sub(outcome.probability).ok()?;
            tails[k + 1] = tails[k + 1].clamp(implied.lower, implied.upper).ok()?;
        }
        let mut possible = self.outcomes.clone();
        for (k, outcome) in possible.iter_mut().enumerate() {
            let implied = tails[k].sub(tails[k + 1]).ok()?;
            outcome.probability = outcome.probability.clamp(implied.lower, implied.upper).ok()?;
        }
        possible.truncate(count.min(tail_caps.len()));
        let mass = Interval::sum(possible.iter().map(|outcome| outcome.probability)).ok()?;
        mass.contains(1.0).then_some(possible)
    }

    pub(super) fn validate(&self, through: &Watermark) -> Result<()> {
        use super::kernel::ARRIVAL_BOUNDARIES_NS;
        self.trained_through.validate()?;
        self.first_scored_at.validate()?;
        self.scored_through.validate()?;
        let context = self.key.context;
        if self.key.arrival_band > ARRIVAL_BOUNDARIES_NS.len()
            || self.key.end_ns
                <= self
                    .key
                    .arrival_band
                    .checked_sub(1)
                    .and_then(|index| ARRIVAL_BOUNDARIES_NS.get(index))
                    .copied()
                    .unwrap_or(0)
            || ARRIVAL_BOUNDARIES_NS
                .get(self.key.arrival_band)
                .is_some_and(|&end| self.key.end_ns > end)
            || self.key.trade_lot_band >= TRADE_LOT_BOUNDARIES.len()
            || context.spread_ticks <= 0
            || !matches!(context.quote.side, -1 | 1)
            || !(1..=MAX_CALIBRATED_FILL_LOTS).contains(&context.quote.remaining_lots)
            || !(-1..=1).contains(&context.imbalance)
            || context
                .reference_imbalance
                .is_some_and(|value| !(-1..=1).contains(&value))
            || self.outcomes.len() != (self.key.maximum_lots() + 1) as usize
            || self.fill_tails.len() + 1 != self.outcomes.len()
            || self.training_samples == 0
            || self.scored_samples == 0
            || self.valid_until_ns == 0
            || self.trained_through.sequence >= self.first_scored_at.sequence
            || self.first_scored_at.sequence >= self.scored_through.sequence
            || self.scored_through.sequence > through.sequence
            || (self.scored_through.sequence == through.sequence && self.scored_through != *through)
            || [self.fill_brier, self.lots_mse, self.joint_mse]
                .into_iter()
                .any(|value| !value.is_finite() || value < 0.0)
        {
            return Err("invalid conditional Maker fill evidence".into());
        }
        self.price_match.validate()?;
        if self.price_match.lower < 0.0 || self.price_match.upper > 1.0 {
            return Err("invalid aggregate price match probability".into());
        }
        nominal_probabilities(
            &self
                .outcomes
                .iter()
                .map(|outcome| outcome.probability)
                .collect::<Vec<_>>(),
        )?;
        for outcome in &self.outcomes {
            outcome.mark_move_ticks.validate()?;
        }
        for tail in &self.fill_tails {
            tail.validate()?;
            if tail.lower < 0.0 || tail.upper > 1.0 {
                return Err("conditional fill tail outside unit interval".into());
            }
        }
        if self.outcomes_with_service(&[1.0; MAX_CALIBRATED_FILL_LOTS as usize + 1]).is_none() {
            return Err("conditional fill tails and quantity atoms are inconsistent".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillMoments {
    pub probability: Interval,
    pub lots: Interval,
    /// E[F × ΔM] in unsigned Maker lots × Mark ticks; side is applied in Reward.
    pub lot_mark_ticks: Option<Interval>,
}

impl FillMoments {
    pub fn zero() -> Self {
        Self {
            probability: Interval::point(0.0),
            lots: Interval::point(0.0),
            lot_mark_ticks: Some(Interval::point(0.0)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalFillForecast {
    pub key: FillCellKey,
    pub moments: FillMoments,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderForecast {
    pub order: crate::joint::control::OrderKey,
    pub context: FillContext,
    pub price_ticks: i64,
    pub moments: FillMoments,
    /// Quantity-weighted E[F × ΔM] / E[F], present only if the fill volume
    /// is separated from zero. Reward uses the joint moment directly.
    pub mark_ticks_given_fill: Option<Interval>,
    pub calibrated_rows: usize,
    /// Frozen before exposure, scored only against the matching public cell.
    pub conditional: Vec<ConditionalFillForecast>,
}
