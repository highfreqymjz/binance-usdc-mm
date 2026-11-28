//! Public sweep allocation and conditional FIFO inputs for live execution.
use super::qvi::cell_enclosure::Interval;
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

/// Conditional distance to the end of one resting generation. The nominal
/// distance drives the represented execution branch. Its optional support
/// accompanies pooled no-fill service, where all distances share one order
/// quantity and generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FifoQueue {
    pub(super) priority: u64,
    pub(super) original: i64,
    pub(super) tail: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) tail_lower: Option<i64>,
}

impl FifoQueue {
    pub(super) fn remaining(self) -> i64 {
        self.tail.min(self.original)
    }

    pub(super) fn ahead(self) -> i64 {
        self.tail.saturating_sub(self.original).max(0)
    }

    pub(super) fn serve(self, lower: i64, upper: Option<i64>) -> Self {
        let tail = self.tail.saturating_sub(lower).max(0);
        let support_lower = upper.map_or(0, |upper| {
            self.tail_lower.unwrap_or(self.tail).saturating_sub(upper).max(0)
        });
        // A range crossing a fill boundary has multiple executable states.
        // The representative stays in its own state and the caller charges
        // the omitted allocation through the joint projection ledger.
        let tail_lower = (support_lower < tail
            && support_lower.min(self.original) == tail.min(self.original))
            .then_some(support_lower);
        Self { tail, tail_lower, ..self }
    }

    pub(super) fn fill_bounds(self, lower: i64, upper: Option<i64>) -> (i64, i64) {
        let lo = self.tail_lower.unwrap_or(self.tail);
        let fill = |tail: i64, service: i64| {
            let queue = Self { tail, ..self };
            fifo_fill_lots(service, queue.ahead(), queue.remaining())
        };
        let minimum = fill(lo, lower).min(fill(self.tail, lower));
        let peak = self.original.clamp(lo, self.tail);
        let maximum = upper.map_or(peak.min(self.original), |upper| fill(peak, upper));
        (minimum, maximum)
    }
}

/// Quantity served by one common aggressor mark at a FIFO position, in lots.
/// The caller supplies nonnegative queue volume and remaining order quantity.
pub(super) fn fifo_fill_lots(sweep: i64, ahead: i64, remaining: i64) -> i64 {
    sweep.saturating_sub(ahead).clamp(0, remaining)
}

/// Assign absolute sweep thresholds in price-time order. A later order
/// can only execute after all earlier executable lots.
pub(super) struct FifoPositions {
    reducible: i128,
    own_ahead: i64,
    external_ahead: i64,
}

impl FifoPositions {
    pub(super) fn new(side: i8, inventory: i64) -> Self {
        Self {
            reducible: (-i128::from(side) * i128::from(inventory)).max(0),
            own_ahead: 0,
            external_ahead: 0,
        }
    }

    pub(super) fn append(
        &mut self,
        external: i64,
        remaining: i64,
        reduce_only: bool,
    ) -> Result<(i64, i64)> {
        if external < 0 || remaining < 0 {
            return Err("negative FIFO queue volume".into());
        }
        self.external_ahead = self.external_ahead.max(external);
        let ahead = self.own_ahead
            .checked_add(self.external_ahead)
            .ok_or("queue volume overflow")?;
        let quantity = if reduce_only {
            i128::from(remaining).min(self.reducible) as i64
        } else {
            remaining
        };
        self.reducible = (self.reducible - i128::from(quantity)).max(0);
        self.own_ahead = self.own_ahead
            .checked_add(quantity)
            .ok_or("own sweep volume overflow")?;
        Ok((ahead, quantity))
    }
}

/// Positive zero-offset quantity regions, in support order. Finite regions
/// of a validated MarkLaw are disjoint and all precede the geometric tail.
#[derive(Debug)]
pub(super) struct SweepSupport {
    finite: Vec<(i64, i64)>,
    tail: Option<i64>,
}

impl SweepSupport {
    pub(super) fn new(marks: &super::hawkes::MarkLaw) -> Self {
        let mut finite: Vec<_> = marks.bins.iter()
            .filter(|bin| bin.offset == 0 && bin.probability > 0.0)
            .map(|bin| (bin.lower, bin.upper))
            .collect();
        finite.sort_unstable();
        let tail = (marks.tail_offset == 0 && marks.tail_probability > 0.0)
            .then_some(marks.tail_start);
        Self { finite, tail }
    }

    fn first_at_or_after(&self, lower: i64) -> Option<i64> {
        let index = self.finite.partition_point(|&(_, upper)| upper < lower);
        self.finite.get(index).map(|&(start, _)| start.max(lower))
            .or_else(|| self.tail.map(|start| start.max(lower)))
    }

    fn last_at_or_before(&self, upper: i64) -> Option<i64> {
        if self.tail.is_some_and(|start| start <= upper) {
            return Some(upper);
        }
        let index = self.finite.partition_point(|&(lower, _)| lower <= upper);
        self.finite.get(index.checked_sub(1)?)
            .map(|&(_, end)| end.min(upper))
    }
}

/// Partition a mark cell at each order's first and full fill. Inside a
/// partial-fill interval, quantities at the lower endpoint represent the
/// interval. The visitor receives whether the representative quantity fills
/// any order. The caller integrates the mark mass and bounds the projection.
pub(super) fn visit_fifo_intervals(
    positions: impl IntoIterator<Item = (i64, i64)>,
    mut lower: i64,
    upper: Option<i64>,
    support: &SweepSupport,
    mut visit: impl FnMut(i64, Option<i64>, bool) -> Result<()>,
) -> Result<()> {
    // FIFO position construction orders thresholds by cumulative service.
    let mut positions_by_threshold = positions.into_iter().filter(|(_, remaining)| *remaining > 0);
    let mut current = positions_by_threshold.next();
    let first_ahead = current.map(|(ahead, _)| ahead);
    loop {
        let mut end = upper;
        while let Some((ahead, remaining)) = current {
            let full = ahead.checked_add(remaining).ok_or("sweep threshold overflow")?;
            if lower >= full {
                current = positions_by_threshold.next();
                continue;
            }
            let boundary = if lower <= ahead { ahead } else { full - 1 };
            end = Some(upper.map_or(boundary, |hi| hi.min(boundary)));
            break;
        }
        if let Some(quantity) = support.first_at_or_after(lower)
            .filter(|&quantity| end.is_none_or(|hi| quantity <= hi))
        {
            let last = match end {
                Some(end) => Some(support.last_at_or_before(end)
                    .ok_or("FIFO interval lost its supported endpoint")?),
                None if support.tail.is_none() => Some(support.finite.last()
                    .ok_or("FIFO interval lost its supported endpoint")?.1),
                None => None,
            };
            visit(quantity, last, first_ahead.is_some_and(|ahead| quantity > ahead))?;
        }
        if end == upper {
            return Ok(());
        }
        lower = end
            .and_then(|hi| hi.checked_add(1))
            .ok_or("sweep threshold overflow")?;
    }
}

type MarkInterval = (usize, i64, Option<i64>);
type ReleasedMesh = std::sync::Arc<[f64]>;

#[derive(Debug, Default)]
struct MarkStatistics {
    probability: Option<f64>,
    mass: Option<Interval>,
    excitation: Option<f64>,
}

#[derive(Debug, Default)]
struct ReleasedMeshes {
    nodes: usize,
    by_interval: std::collections::HashMap<(u64, u64), ReleasedMesh>,
}

/// Market predictions shared by execution alternatives in one decision.
#[derive(Debug)]
pub(crate) struct PublicForecastCache {
    axes: Vec<usize>,
    dimension: usize,
    capacity: usize,
    rates: std::sync::Mutex<std::collections::HashMap<Vec<u64>, [f64; 2]>>,
    marks: std::sync::Mutex<std::collections::HashMap<MarkInterval, MarkStatistics>>,
    meshes: std::sync::Mutex<ReleasedMeshes>,
}

impl PublicForecastCache {
    pub(crate) fn new(params: &FifoParameters, capacity: usize) -> Option<Self> {
        use super::belief_qvi::Nonlinear;
        let [buy, sell] = params.rates.as_slice() else {
            return None;
        };
        let dimension = buy.coefficients.len();
        let mut axes = BTreeSet::new();
        for rate in [buy, sell] {
            let [Nonlinear::HawkesMark { features, memory_axes, .. }] = rate.nonlinear.as_slice()
            else {
                return None;
            };
            axes.extend(memory_axes.iter().flatten().copied());
            if features.iter().any(|field| !field.nonlinear.is_empty()) {
                return None;
            }
            for field in std::iter::once(rate).chain(features) {
                if field.coefficients.len() != dimension {
                    return None;
                }
                axes.extend(field.coefficients.iter().enumerate()
                    .filter_map(|(axis, &weight)| (weight != 0.0).then_some(axis)));
            }
        }
        Some(Self {
            axes: axes.into_iter().collect(),
            dimension,
            capacity,
            rates: std::sync::Mutex::default(),
            marks: std::sync::Mutex::default(),
            meshes: std::sync::Mutex::default(),
        })
    }

    pub(super) fn rates(&self, params: &FifoParameters, x: &[f64]) -> Result<[f64; 2]> {
        if x.len() != self.dimension || x.iter().any(|v| !v.is_finite()) {
            return params.public_rates(x);
        }
        let key: Option<Vec<_>> = self.axes.iter()
            .map(|&axis| x.get(axis).map(|v| v.to_bits()))
            .collect();
        let Some(key) = key else {
            return params.public_rates(x);
        };
        let mut values = self.rates.lock().map_err(|_| "public intensity cache poisoned")?;
        if let Some(&rates) = values.get(&key) {
            return Ok(rates);
        }
        let rates = params.public_rates(x)?;
        if values.len() < self.capacity {
            values.insert(key, rates);
        }
        Ok(rates)
    }

    /// The cache belongs to one released propagation policy. Identical
    /// starts and durations therefore use the same ordered quadrature grid.
    pub(super) fn mesh(
        &self,
        start: f64,
        duration: f64,
        build: impl FnOnce() -> Result<Vec<f64>>,
    ) -> Result<ReleasedMesh> {
        let key = (start.to_bits(), duration.to_bits());
        let mut meshes = self.meshes.lock().map_err(|_| "public mesh cache poisoned")?;
        if let Some(mesh) = meshes.by_interval.get(&key) {
            return Ok(mesh.clone());
        }
        let mesh: ReleasedMesh = build()?.into();
        if mesh.len() <= self.capacity.saturating_sub(meshes.nodes) {
            meshes.nodes += mesh.len();
            meshes.by_interval.insert(key, mesh.clone());
        }
        Ok(mesh)
    }

    fn mark_statistic<T: Copy>(
        &self,
        key: MarkInterval,
        field: impl Fn(&mut MarkStatistics) -> &mut Option<T>,
        calculate: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let mut marks = self.marks.lock().map_err(|_| "public mark cache poisoned")?;
        if let Some(statistics) = marks.get_mut(&key) {
            let value = field(statistics);
            if let Some(cached) = *value {
                return Ok(cached);
            }
            let computed = calculate()?;
            *value = Some(computed);
            return Ok(computed);
        }
        let computed = calculate()?;
        if marks.len() < self.capacity {
            *field(marks.entry(key).or_default()) = Some(computed);
        }
        Ok(computed)
    }

    pub(super) fn interval_probability(
        &self,
        channel: usize,
        marks: &super::hawkes::MarkLaw,
        lower: i64,
        upper: Option<i64>,
    ) -> Result<f64> {
        self.mark_statistic(
            (channel, lower, upper),
            |entry| &mut entry.probability,
            || marks.quantity_interval_mass_below_range(0, lower, upper),
        )
    }

    pub(super) fn mass_enclosure(
        &self,
        channel: usize,
        marks: &super::hawkes::MarkLaw,
        lower: i64,
        upper: Option<i64>,
    ) -> Result<Interval> {
        self.mark_statistic(
            (channel, lower, upper),
            |entry| &mut entry.mass,
            || marks.quantity_mass_enclosure(0, lower, upper),
        )
    }

    pub(super) fn excitation(
        &self,
        channel: usize,
        source: &super::hawkes::Channel,
        lower: i64,
        upper: Option<i64>,
    ) -> Result<f64> {
        self.mark_statistic(
            (channel, lower, upper),
            |entry| &mut entry.excitation,
            || source.conditional_excitation(lower, upper),
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FifoParameters {
    pub flow: String,
    pub rates: Vec<super::belief_qvi::Affine>,
    pub cells: Vec<Vec<Vec<super::hawkes::SweepCell>>>,
    pub maker_fee_rate: f64,
    /// The Maker rate is the generator's declared Shadow assumption, not an
    /// account fee schedule (`Generator::declared_maker_fee_millibp`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub maker_fee_declared: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tick_atoms: Option<i64>,
    pub wealth: super::wealth::LinearWealth,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub activation_rates: Vec<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub amend_activation_rates: Vec<f64>,
    pub touch_axes: [usize; 2],
    /// Cumulative external depth in lots by tick distance, ordered [ask, bid].
    pub cumulative_depth_lots: [Vec<i64>; 2],
}

pub(super) fn valid_cumulative_depth([asks, bids]: &[Vec<i64>; 2]) -> bool {
    asks.len() == bids.len()
        && [asks, bids].into_iter().all(|depth| {
            depth.first().is_some_and(|&lots| lots >= 0)
                && depth.windows(2).all(|pair| pair[0] <= pair[1])
        })
}

impl FifoParameters {
    pub(crate) fn public_trade_bin(&self, label: &str) -> Option<(usize, usize)> {
        let (channel, suffix) = match label.strip_prefix("tb:v") {
            Some(suffix) => (0, suffix),
            None => (1, label.strip_prefix("ts:v")?),
        };
        if suffix.is_empty()
            || !suffix.bytes().all(|digit| digit.is_ascii_digit())
            || (suffix.len() > 1 && suffix.starts_with('0'))
        {
            return None;
        }
        let bin = suffix.parse::<usize>().ok()?;
        self.cells.get(channel)?.get(bin)?;
        Some((channel, bin))
    }

    pub(super) fn supports_public_quantity(
        &self,
        label: &str,
        aggressor_side: i8,
        lower: i64,
        upper: Option<i64>,
    ) -> bool {
        let Some((channel, bin)) = self.public_trade_bin(label) else {
            return false;
        };
        if !matches!((channel, aggressor_side), (0, 1) | (1, -1)) {
            return false;
        }
        let cells = &self.cells[channel][bin];
        let Some(start) = cells.partition_point(|cell| cell.lower <= lower).checked_sub(1) else {
            return false;
        };
        let mut next = lower;
        for cell in &cells[start..] {
            if next < cell.lower {
                return false;
            }
            let Some(end) = cell.upper else {
                return true;
            };
            if next > end {
                return false;
            }
            if upper.is_some_and(|upper| end >= upper) {
                return true;
            }
            let Some(after_end) = end.checked_add(1) else {
                return false;
            };
            next = after_end;
        }
        false
    }

    pub fn hawkes_parameters(&self) -> Result<&super::shared::Shared<super::hawkes::Parameters>> {
        self.channel_parameters(0)
    }

    fn channel_parameters(&self, channel: usize) -> Result<&super::shared::Shared<super::hawkes::Parameters>> {
        use super::belief_qvi::Nonlinear;
        let field = self.rates.get(channel).ok_or("public FIFO channel absent")?;
        let [Nonlinear::HawkesMark { parameters, channel: source, .. }] = field.nonlinear.as_slice() else {
            return Err("public FIFO intensity has no Hawkes source".into());
        };
        if *source != channel {
            return Err("public FIFO source channel differs".into());
        }
        Ok(parameters)
    }

    pub(super) fn hawkes_channel(&self, channel: usize) -> Result<&super::hawkes::Channel> {
        self.channel_parameters(channel)?.channels.get(channel)
            .ok_or_else(|| "FIFO source absent".into())
    }

    pub(super) fn public_rates(&self, x: &[f64]) -> Result<[f64; 2]> {
        let [buy, sell] = self.rates.as_slice() else {
            return Err("public FIFO law requires two channels".into());
        };
        Ok([
            super::belief_qvi::nonnegative_joint(buy.at(x)?)?,
            super::belief_qvi::nonnegative_joint(sell.at(x)?)?,
        ])
    }


    pub(super) fn order_ticks(&self, price_atoms: Option<i64>) -> Result<Option<f64>> {
        let (Some(atoms), Some(tick)) = (price_atoms, self.tick_atoms) else {
            return Ok(None);
        };
        if tick <= 0 || atoms <= 0 || atoms % tick != 0 || atoms / tick > 9_007_199_254_740_991 {
            return Err("FIFO order price is not an exact positive tick value".into());
        }
        Ok(Some((atoms / tick) as f64))
    }

}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OrderKey {
    pub id: u64,
    pub generation: u64,
}
