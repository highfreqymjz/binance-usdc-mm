//! Conditional Maker execution at the shared public first-arrival boundary.
use super::{
    interval::{Interval, nominal_probabilities},
    kernel::KernelOrder,
    market::Touch,
    model::{CommandQuote, MarketFeature, Watermark},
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
        if maximum < 0 {
            return Vec::new();
        }
        let exact_through = maximum.min(1);
        let mut bands = (0..=exact_through).map(|lots| (lots, lots)).collect::<Vec<_>>();
        let mut lower = 2_i64;
        while lower <= maximum {
            let width = lower;
            let upper = lower.checked_add(width - 1).unwrap_or(i64::MAX).min(maximum);
            bands.push((lower, upper));
            if upper == maximum {
                break;
            }
            lower = upper + 1;
        }
        bands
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

/// Tail probability and joint endpoint Mark moment for a FIFO quantity cutoff.
pub(super) fn projected_fill_tail(
    outcomes: &[ProjectedFill], minimum_lots: i64, mark_support: Interval,
) -> Result<(Interval, Interval)> {
    use super::reward::conditional_interval_mixture;

    if minimum_lots <= 0 {
        return Err("FIFO tail cutoff must be positive".into());
    }
    let threshold = minimum_lots as f64;
    let zero = Interval::point(0.0);
    let mut probabilities = Vec::with_capacity(outcomes.len());
    let mut mark_moments = Vec::with_capacity(outcomes.len());
    for atom in outcomes {
        let (indicator, mark) = if atom.lots.upper < threshold {
            (zero, zero)
        } else if atom.lots.lower >= threshold {
            (Interval::point(1.0), atom.outcome.mark_move_ticks)
        } else {
            // A partial band only identifies its unconditional Mark mean.
            // The retained subset may have any Mark in the full support.
            (Interval::new(0.0, 1.0)?, zero.hull(mark_support))
        };
        probabilities.push((atom.outcome.probability, indicator));
        mark_moments.push((atom.outcome.probability, mark));
    }
    Ok((
        conditional_interval_mixture(&probabilities)?.probability()?,
        conditional_interval_mixture(&mark_moments)?,
    ))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FillCell {
    pub key: FillCellKey,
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
    pub(super) fn service_applies(&self, key: FillCellKey) -> bool {
        self.shared_service && self.key == key.service_key()
            && self.joint_service_features.binary_search(&key.context.service_feature_signature()).is_ok()
    }

    /// Project the joint constraints on the shared FIFO tails onto each
    /// quantity atom. The public row's mass is independent of this projection.
    pub(super) fn outcomes_with_service_for_bands(
        &self,
        structural_tails: &[Interval],
        physical_tails: &[Interval],
        service_rate: Option<Interval>,
        quantity_cell_mass: f64,
        maximum_lots: i64,
        mark_support: Interval,
        bands: &[(i64, i64)],
    ) -> Option<Vec<ProjectedFill>> {
        if maximum_lots < 0 {
            return None;
        }
        let count = bands.len();
        if bands.last().map(|band| band.1) != Some(maximum_lots)
            || structural_tails.len() != count.saturating_sub(1)
            || physical_tails.len() != structural_tails.len()
        {
            return None;
        }
        let mass = if quantity_cell_mass == 1.0 {
            Interval::point(1.0)
        } else if quantity_cell_mass.next_down() > 0.0 {
            Interval::new(quantity_cell_mass.next_down(), quantity_cell_mass.next_up().min(1.0)).ok()?
        } else {
            Interval::new(0.0, 1.0).ok()?
        };
        // Transfer a marginal constraint to the current public quantity row
        // through Frechet bounds, preserving its unknown dependence.
        let on_quantity_row = |probability: Interval| -> Option<Interval> {
            if mass.lower <= 0.0 {
                return Interval::new(0.0, 1.0).ok();
            }
            let joint = intersection_probability(probability, mass).ok()?;
            Interval::new(
                (joint.lower / mass.upper).next_down().max(0.0),
                (joint.upper / mass.lower).next_up().min(1.0),
            ).ok()
        };
        let price = if self.shared_service { Interval::point(1.0) }
            else { on_quantity_row(self.price_match)? };
        let mut tails = Vec::with_capacity(count + 1);
        tails.push(Interval::point(1.0));
        for (&tail, &physical) in structural_tails.iter().zip(physical_tails) {
            let calibrated = match service_rate.or(self.fill_rate_log_multiplier) {
                Some(rate) => calibrate_hazard_tail(tail, rate).ok()?,
                None => tail,
            };
            // Calibration changes effective FIFO service, while a fill of k
            // lots still requires at least k lots of public traded volume.
            // A contradictory calibration has no qualified projection.
            let calibrated = calibrated.clamp(0.0, physical.upper).ok()?;
            tails.push(intersection_probability(calibrated, price).ok()?);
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
        let trained_bands = self.key.quantity_bands();
        let mut projected = Vec::with_capacity(count);
        for (index, &(lower, upper)) in bands.iter().enumerate() {
            let trained_band = trained_bands.get(index).copied();
            let implied = tails[index].sub(tails[index + 1]).ok()?.clamp(0.0, 1.0).ok()?;
            let trained = trained_band.filter(|&(trained_lower, trained_upper)| {
                !self.shared_service && lower == trained_lower && upper == trained_upper
            }).and_then(|_| self.outcomes.get(index));
            let probability = if let Some(trained) = trained {
                let empirical = on_quantity_row(trained.probability)?;
                implied.clamp(empirical.lower, empirical.upper).ok()?
            } else { implied };
            let mark_move_ticks = if let Some(trained) = trained {
                let selected_mass = probability.mul(mass).ok()?.probability().ok()?;
                if selected_mass.lower > 0.0 {
                    // The Mark mean was learned over all public quantities.
                    // Remove the unselected mass using its full Mark support
                    // before conditioning on this public quantity branch.
                    let remainder = trained.probability.sub(selected_mass).ok()?
                        .clamp(0.0, 1.0).ok()?;
                    trained.probability.mul(trained.mark_move_ticks).ok()?
                        .sub(remainder.mul(mark_support).ok()?).ok()?
                        .div_positive(selected_mass).ok()?
                        .clamp(mark_support.lower, mark_support.upper).ok()?
                } else { mark_support }
            } else { mark_support };
            let outcome = FillOutcome { probability, mark_move_ticks };
            projected.push(ProjectedFill {
                lots: Interval::new(lower as f64, upper as f64).ok()?,
                outcome,
            });
        }
        let mass = Interval::sum(projected.iter().map(|fill| fill.outcome.probability)).ok()?;
        mass.contains(1.0).then_some(projected)
    }

    pub(super) fn validate(&self, through: &Watermark) -> Result<()> {
        use super::kernel::ARRIVAL_BOUNDARIES_NS;
        let quantity_bands = self.key.quantity_bands();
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

/// Apply a log-rate correction without forming exp(rate), which may
/// overflow even when the resulting probability is representable.
pub fn calibrate_hazard_tail(tail: Interval, rate: Interval) -> Result<Interval> {
    tail.validate()?;
    rate.validate()?;
    if tail.lower < 0.0 || tail.upper > 1.0 {
        return Err("structural service tail outside unit interval".into());
    }
    let transform = |probability: f64, log_multiplier: f64, upper: bool| {
        if probability == 0.0 || probability == 1.0 {
            return probability;
        }
        let hazard = -(-probability).ln_1p();
        let hazard = if upper { hazard.next_up() } else { hazard.next_down().max(0.0) };
        if hazard == 0.0 {
            return 0.0;
        }
        let log_hazard = if upper { hazard.ln().next_up() } else { hazard.ln().next_down() };
        let scaled = if upper {
            (log_hazard + log_multiplier).next_up().exp().next_up()
        } else {
            (log_hazard + log_multiplier).next_down().exp().next_down().max(0.0)
        };
        let transformed = -(-scaled).exp_m1();
        if upper { transformed.next_up().min(1.0) }
        else { transformed.next_down().max(0.0) }
    };
    Interval::new(transform(tail.lower, rate.lower, false), transform(tail.upper, rate.upper, true))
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
