//! Conditional Maker execution at the shared public first-arrival boundary.
use super::{
    interval::{Interval, nominal_probabilities},
    kernel::KernelOrder,
    market::Touch,
    model::{CommandQuote, MarketFeature, Watermark},
    reward::validate_mixture_mass_iter,
};
use crate::Result;
use serde::{Deserialize, Serialize};


#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillContext {
    pub quote: CommandQuote,
    pub spread_ticks: i64,
    pub ahead_microlots: i64,
    pub imbalance_micros: i32,
    pub reference_imbalance_micros: Option<i32>,
}

impl FillContext {
    pub fn new(
        touch: &Touch,
        order: &KernelOrder,
        features: &[MarketFeature],
        values: &[f64],
    ) -> Result<Self> {
        let (imbalance_micros, reference_imbalance_micros) = Self::market_features(touch, features, values);
        Ok(Self {
            quote: CommandQuote::at_touch(order, touch)?,
            spread_ticks: touch.spread_ticks(),
            ahead_microlots: Self::ahead_microlots(order.ahead_lots.upper),
            imbalance_micros,
            reference_imbalance_micros,
        })
    }

    pub(super) fn ahead_microlots(ahead: f64) -> i64 {
        (ahead * 1_000_000.0).round() as i64
    }

    pub(super) fn market_features(
        touch: &Touch,
        features: &[MarketFeature],
        values: &[f64],
    ) -> (i32, Option<i32>) {
        let depth: f64 = touch.depth_lots.iter().map(|&lots| lots as f64).sum();
        let imbalance = (touch.depth_lots[0] as f64 - touch.depth_lots[1] as f64) / depth.max(1.0);
        let reference_imbalance = features
            .iter()
            .position(|feature| *feature == MarketFeature::ReferenceImbalance)
            .and_then(|index| values.get(index).copied())
            .map(|value| (value.clamp(-1.0, 1.0) * 1_000_000.0).round() as i32);
        (((imbalance.clamp(-1.0, 1.0) * 1_000_000.0).round() as i32), reference_imbalance)
    }

    pub fn service_feature_cells(self) -> [u16; 6] {
        [self.quote.passive_offset_ticks, self.spread_ticks, self.ahead_microlots,
            i64::from(self.imbalance_micros),
            i64::from(self.reference_imbalance_micros.unwrap_or(0)),
            self.quote.remaining_lots]
            .map(|value| {
                let exponent = (u64::BITS - value.unsigned_abs().leading_zeros()) as u16;
                u16::from(value < 0) * 128 + exponent
            })
    }

    /// Identity of a jointly observed dyadic feature combination.
    pub fn service_feature_signature(self) -> u64 {
        self.service_feature_cells().into_iter()
            .fold(0, |signature, cell| (signature << 8) | u64::from(cell))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillCellKey {
    pub context: FillContext,
    pub arrival_band: usize,
    pub end_ns: u64,
}

impl FillCellKey {
    /// The FIFO predictor carries queue, size and public-state dependence.
    /// One prospective service-rate correction is shared over its arrival
    /// band, side and reference-feature family, including shortened reviews.
    pub fn service_key(mut self) -> Self {
        self.context.quote.remaining_lots = 1;
        self.context.quote.passive_offset_ticks = 0;
        self.context.spread_ticks = 1;
        self.context.ahead_microlots = 0;
        self.context.imbalance_micros = 0;
        self.context.reference_imbalance_micros =
            self.context.reference_imbalance_micros.map(|_| 0);
        self.end_ns = super::kernel::ARRIVAL_BOUNDARIES_NS.get(self.arrival_band)
            .copied().unwrap_or(u64::MAX);
        self
    }

    pub(super) fn for_trade(
        context: FillContext,
        time_support_seconds: Interval,
    ) -> Result<Self> {
        use super::kernel::ARRIVAL_BOUNDARIES_NS;
        let start_ns = (time_support_seconds.lower * 1e9).round() as u64;
        Ok(Self {
            context,
            arrival_band: ARRIVAL_BOUNDARIES_NS.partition_point(|&edge| edge <= start_ns),
            end_ns: (time_support_seconds.upper * 1e9).round() as u64,
        })
    }

    pub fn maximum_lots(self) -> i64 {
        self.context.quote.remaining_lots
    }

    /// Keep zero and one lot exact, then double the width of each quantity
    /// segment so support grows logarithmically with order size.
    pub fn quantity_bands(self) -> Vec<(i64, i64)> {
        Self::quantity_bands_through(self.maximum_lots())
    }

    pub(super) fn quantity_bands_through(maximum: i64) -> Vec<(i64, i64)> {
        Self::quantity_band_iter(maximum).collect()
    }

    pub(super) fn quantity_band_count(maximum: i64) -> usize {
        Self::quantity_band_iter(maximum).count()
    }

    fn quantity_band_iter(maximum: i64) -> impl Iterator<Item = (i64, i64)> {
        std::iter::successors((maximum >= 0).then_some(0_i64), move |&lower| {
            if lower == 0 {
                (maximum >= 1).then_some(1)
            } else {
                match lower.checked_mul(2) {
                    Some(next) if next <= maximum => Some(next),
                    Some(_) => None,
                    None => None,
                }
            }
        }).map(move |lower| (lower, lower.saturating_add((lower - 1).max(0)).min(maximum)))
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

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub(super) struct ProjectedFill {
    pub lots: Interval,
    pub outcome: FillOutcome,
}

/// Prospective labels rooted in matching venue-native public and private identities.
pub const NATIVE_TRADE_EVIDENCE_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillCell {
    pub key: FillCellKey,
    pub market_basis_sha256: String,
    pub native_trade_evidence_version: u32,
    /// Shared structural service correction. Conditional price and Mark
    /// estimates are consumed only from a separately qualified local cell.
    pub shared_service: bool,
    /// Prospectively covered dyadic feature cells of the shared service law.
    pub service_feature_cells: [Vec<u16>; 6],
    pub joint_service_features: Vec<u64>,
    /// Indexed by the cell's quantity bands. The zero band includes unmatched prices.
    pub outcomes: Vec<FillOutcome>,
    /// Probability that an aggregate notification is at the quote price.
    pub price_match: Interval,
    /// Cumulative probabilities at each positive quantity band's lower edge.
    pub fill_tails: Vec<Interval>,
    /// Prospective log-rate correction learned from scored own-order labels.
    pub fill_rate_log_multiplier: Option<Interval>,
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
    /// Compare the calibrated law and its applicability independently of its scoring history.
    pub(super) fn same_calibration(&self, other: &Self) -> bool {
        self.key == other.key
            && self.market_basis_sha256 == other.market_basis_sha256
            && self.native_trade_evidence_version == other.native_trade_evidence_version
            && self.shared_service == other.shared_service
            && self.service_feature_cells == other.service_feature_cells
            && self.joint_service_features == other.joint_service_features
            && self.outcomes == other.outcomes
            && self.price_match == other.price_match
            && self.fill_tails == other.fill_tails
            && self.fill_rate_log_multiplier == other.fill_rate_log_multiplier
            && self.valid_until_ns == other.valid_until_ns
    }

    pub(super) fn service_applies(&self, key: FillCellKey) -> bool {
        self.shared_service && self.key == key.service_key()
            && self.joint_service_features.binary_search(&key.context.service_feature_signature()).is_ok()
    }

    /// Project the exact order cell onto one aggregate arrival's complete
    /// positive quantity support. The public row's mass stays unchanged.
    pub(super) fn outcomes_with_service_for_bands(
        &self,
        structural_tails: &[Interval],
        physical_tails: &[Interval],
        service_rate: Option<Interval>,
        maximum_lots: i64,
        mark_support: Interval,
        bands: &[(i64, i64)],
    ) -> Option<Vec<ProjectedFill>> {
        if self.shared_service || maximum_lots < 0 {
            return None;
        }
        let count = bands.len();
        if bands.last().map(|band| band.1) != Some(maximum_lots)
            || structural_tails.len() != count.saturating_sub(1)
            || physical_tails.len() != structural_tails.len()
        {
            return None;
        }
        let trained_bands = self.key.quantity_bands();
        let mut tails = Vec::with_capacity(count + 1);
        tails.push(Interval::point(1.0));
        for (index, (&tail, &physical)) in structural_tails.iter().zip(physical_tails).enumerate() {
            let calibrated = match service_rate.or(self.fill_rate_log_multiplier) {
                Some(rate) => calibrate_hazard_tail(tail, rate).ok()?,
                None => tail,
            };
            // Calibration changes effective FIFO service, while a fill of k
            // lots still requires at least k lots of public traded volume.
            // A contradictory calibration has no qualified projection.
            let calibrated = calibrated.clamp(0.0, physical.upper).ok()?;
            let mut qualified = intersection_probability(calibrated, self.price_match).ok()?;
            if trained_bands.get(index + 1).is_some_and(|band| band.0 == bands[index + 1].0) {
                let empirical = self.fill_tails.get(index)?;
                qualified = qualified.clamp(empirical.lower, empirical.upper).ok()?;
            }
            tails.push(qualified);
        }
        tails.push(Interval::point(0.0));
        // Enforce monotone service tails. The final zero tail is exact.
        for index in 1..tails.len() {
            tails[index].upper = tails[index].upper.min(tails[index - 1].upper);
        }
        for index in (1..tails.len()).rev() {
            tails[index - 1].lower = tails[index - 1].lower.max(tails[index].lower);
        }
        if tails.iter().any(|tail| tail.lower > tail.upper) {
            return None;
        }
        let mut projected = Vec::with_capacity(count);
        for (index, &(lower, upper)) in bands.iter().enumerate() {
            let implied = tails[index].sub(tails[index + 1]).ok()?.clamp(0.0, 1.0).ok()?;
            let trained = trained_bands.get(index).copied()
                .filter(|&(trained_lower, trained_upper)| {
                    lower == trained_lower && upper == trained_upper
                })
                .and_then(|_| self.outcomes.get(index));
            let probability = if let Some(trained) = trained {
                implied.clamp(trained.probability.lower, trained.probability.upper).ok()?
            } else { implied };
            let mark_move_ticks = match trained {
                Some(trained) if probability.lower > 0.0 => trained.mark_move_ticks
                    .clamp(mark_support.lower, mark_support.upper).ok()?,
                _ => mark_support,
            };
            let outcome = FillOutcome { probability, mark_move_ticks };
            projected.push(ProjectedFill {
                lots: Interval::from_integer(i128::from(lower))
                    .hull(Interval::from_integer(i128::from(upper))),
                outcome,
            });
        }
        let mut suffix = Interval::point(0.0);
        for (fill, tail) in projected.iter().zip(&tails[..count]).rev() {
            suffix = suffix.add(fill.outcome.probability).ok()?.clamp(tail.lower, tail.upper).ok()?;
        }
        validate_mixture_mass_iter(projected.iter().map(|fill| (fill.outcome.probability, ()))).ok()?;
        Some(projected)
    }

    pub(super) fn validate(&self, through: &Watermark) -> Result<()> {
        use super::kernel::ARRIVAL_BOUNDARIES_NS;
        let quantity_bands = self.key.quantity_bands();
        self.trained_through.validate()?;
        self.first_scored_at.validate()?;
        self.scored_through.validate()?;
        let context = self.key.context;
        if self.native_trade_evidence_version != NATIVE_TRADE_EVIDENCE_VERSION
            || self.key.arrival_band > ARRIVAL_BOUNDARIES_NS.len()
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
            || context.spread_ticks <= 0
            || !matches!(context.quote.side, -1 | 1)
            || context.quote.remaining_lots <= 0
            || context.ahead_microlots < 0
            || !(-1_000_000..=1_000_000).contains(&context.imbalance_micros)
            || context.reference_imbalance_micros.is_some_and(|value| !(-1_000_000..=1_000_000).contains(&value))
            || self.outcomes.len() != quantity_bands.len()
            || self.fill_tails.len() + 1 != self.outcomes.len()
            || self.training_samples == 0
            || self.scored_samples == 0
            || self.valid_until_ns == 0
            || self.first_scored_at.sequence >= self.scored_through.sequence
            || self.scored_samples > self.training_samples
            || self.censored_samples > self.training_samples
            || !self.trained_through.covers(&self.scored_through)
            || !through.covers(&self.trained_through)
            || [self.fill_brier, self.lots_mse, self.joint_mse]
                .into_iter()
                .any(|value| !value.is_finite() || value < 0.0)
        {
            return Err("invalid conditional Maker fill evidence".into());
        }
        if self.shared_service && (self.key != self.key.service_key()
            || self.price_match != Interval::point(1.0)
            || self.fill_rate_log_multiplier.is_none()
            || self.service_feature_cells.iter().any(|cells| cells.is_empty()
                || cells.windows(2).any(|pair| pair[0] >= pair[1])
                || cells.iter().any(|&cell| !(cell <= 64 || (129..=192).contains(&cell)))))
        {
            return Err("invalid shared FIFO service calibration".into());
        }
        if (!self.shared_service && !self.joint_service_features.is_empty())
            || self.joint_service_features.windows(2).any(|pair| pair[0] >= pair[1])
            || self.joint_service_features.iter().any(|&signature| {
                signature >> 48 != 0 || self.service_feature_cells.iter().rev().enumerate()
                    .any(|(index, cells)| cells.binary_search(&(((signature >> (8 * index)) & 255) as u16)).is_err())
            })
        {
            return Err("invalid joint FIFO service feature coverage".into());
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
        if self.fill_rate_log_multiplier.is_some_and(|rate| {
            rate.validate().is_err() || !rate.lower.is_finite() || !rate.upper.is_finite()
        }) {
            return Err("invalid structural fill-rate correction".into());
        }
        // These are empirical tails. Check the feasible suffix mass against
        // the empirical atoms directly, without calibrating them a second time.
        let mut suffix = Interval::point(0.0);
        for (index, outcome) in self.outcomes.iter().enumerate().rev() {
            let required = index.checked_sub(1).map_or(Ok(Interval::point(1.0)), |tail| {
                self.fill_tails[tail].clamp(0.0, self.price_match.upper)
            })?;
            suffix = suffix.add(outcome.probability)?
                .clamp(required.lower, required.upper)
                .map_err(|_| "conditional fill tails and quantity atoms are inconsistent".to_string())?;
        }
        Ok(())
    }
}

/// Beyond this absolute log multiplier, an interior binary64 probability
/// is enclosed by the extreme event or survival interval.
pub const SATURATED_LOG_MULTIPLIER: f64 = 1500.0;

/// Evaluate 1 - (1-p)^exp(log_multiplier) at the monotone endpoints.
pub fn calibrate_hazard_tail(tail: Interval, rate: Interval) -> Result<Interval> {
    tail.validate()?;
    rate.validate()?;
    if tail.lower < 0.0 || tail.upper > 1.0 {
        return Err("structural service tail outside unit interval".into());
    }
    let lower = calibrated_hazard_point(tail.lower, rate.lower)?;
    if tail.lower == tail.upper && rate.lower == rate.upper {
        return Ok(lower);
    }
    Interval::new(lower.lower, calibrated_hazard_point(tail.upper, rate.upper)?.upper)
}

fn calibrated_hazard_point(p: f64, log_multiplier: f64) -> Result<Interval> {
    use super::interval::NEGLIGIBLE_SURVIVAL_HAZARD;

    if p == 0.0 || p == 1.0 || log_multiplier == 0.0 {
        return Ok(Interval::point(p));
    }
    let cap = Interval::point(NEGLIGIBLE_SURVIVAL_HAZARD);
    // For a binary64 0 < p < 1, 2^-1074 <= -ln(1-p) < 53.
    // The same e^(3/4) > 2 bound used by exp makes these extreme cases
    // fall outside the representable survival or event-probability range.
    if log_multiplier >= SATURATED_LOG_MULTIPLIER {
        return cap.event_probability();
    }
    if log_multiplier <= -SATURATED_LOG_MULTIPLIER {
        return Interval::new(0.0, f64::from_bits(1));
    }
    let mut hazard = if p <= 0.5 {
        small_probability_hazard(p)?
    } else {
        // 1-p is exact here. Normalize it by powers of two until the
        // residual probability for the series is at most 1/2.
        let mut survival = 1.0 - p;
        let mut shifts = 0;
        while survival < 0.5 {
            survival *= 2.0;
            shifts += 1;
        }
        small_probability_hazard(0.5)?.scale(f64::from(shifts))?
            .add(small_probability_hazard(1.0 - survival)?)?
    };
    let steps = if log_multiplier.abs() <= 350.0 { 1 } else { 4 };
    let multiplier = Interval::point(log_multiplier / f64::from(steps)).exp()?;
    for _ in 0..steps {
        hazard = hazard.mul(multiplier)?.max(Interval::point(0.0)).min(cap);
    }
    hazard.event_probability()
}

fn small_probability_hazard(p: f64) -> Result<Interval> {
    let p = Interval::point(p);
    // -ln(1-p) is the log ratio with z = p/(2-p), where p <= 1/2.
    let z = p.div_positive(Interval::point(2.0).sub(p)?)?.max(Interval::point(0.0));
    super::interval::log_ratio_series(z)
}

fn intersection_probability(left: Interval, right: Interval) -> Result<Interval> {
    let complement = (1.0 - right.lower).next_up();
    Interval::new(
        (left.lower - complement).next_down().max(0.0),
        left.upper.min(right.upper),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn conditional_forecast_requires_current_quantity_identity() -> serde_json::Result<()> {
        let forecast = ConditionalFillForecast {
            key: FillCellKey {
                context: FillContext {
                    quote: CommandQuote { side: 1, passive_offset_ticks: 0, remaining_lots: 1 },
                    spread_ticks: 1,
                    ahead_microlots: 0,
                    imbalance_micros: 0,
                    reference_imbalance_micros: None,
                },
                arrival_band: 0,
                end_ns: 1,
            },
            trade_lot_support: None,
            moments: FillMoments::zero(),
            structural_fill_tails: Vec::new(),
        };
        let mut encoded = serde_json::to_value(&forecast)?;
        assert_eq!(serde_json::from_value::<ConditionalFillForecast>(encoded.clone())?, forecast);
        encoded.as_object_mut().unwrap().remove("trade_lot_support");
        assert!(serde_json::from_value::<ConditionalFillForecast>(encoded).is_err());
        Ok(())
    }

    #[test]
    fn price_match_and_service_keep_dependence_uncertainty() -> Result<()> {
        let intersection = intersection_probability(Interval::point(0.75), Interval::point(0.5))?;
        assert!(intersection.contains(0.25));
        assert_eq!(intersection.upper, 0.5);
        assert!(intersection.lower >= 0.25 - 1e-15);
        assert_eq!(
            intersection_probability(Interval::point(1.0), Interval::point(0.0))?,
            Interval::point(0.0),
        );
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillMoments {
    pub probability: Interval,
    pub lots: Interval,
    /// E[F²] in squared unsigned Maker lots, conditional on the same branch.
    pub lots_squared: Interval,
    /// E[F × ΔM] in unsigned Maker lots × Mark ticks; side is applied in Reward.
    pub lot_mark_ticks: Option<Interval>,
}

impl FillMoments {
    pub fn zero() -> Self {
        Self {
            probability: Interval::point(0.0),
            lots: Interval::point(0.0),
            lots_squared: Interval::point(0.0),
            lot_mark_ticks: Some(Interval::point(0.0)),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConditionalFillForecast {
    pub key: FillCellKey,
    /// Public quantity branch fixed at the forecast cut.
    #[serde(deserialize_with = "Option::deserialize")]
    pub trade_lot_support: Option<(i64, Option<i64>)>,
    pub moments: FillMoments,
    /// Uncalibrated FIFO service tails for this public-arrival row, aligned
    /// with the positive lower edges in `key.quantity_bands()`.
    pub structural_fill_tails: Vec<Interval>,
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
