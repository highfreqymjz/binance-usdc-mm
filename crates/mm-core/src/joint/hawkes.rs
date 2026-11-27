pub mod batch;

use super::numeric::{
    nonnegative_add_upper, positive_mass, sigmoid, stability_certificate,
};
use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Mark {
    pub quantity: i64,
    /// Tick offset from the best quote of the affected side; signed for adds.
    pub offset: i64,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MarkBin {
    pub lower: i64,
    pub upper: i64,
    pub offset: i64,
    pub probability: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MarkLaw {
    pub bins: Vec<MarkBin>,
    /// An unbounded geometric tail, not a maximum observed quantity cutoff.
    pub tail_start: i64,
    pub tail_probability: f64,
    pub tail_success: f64,
    pub tail_offset: i64,
}
impl MarkLaw {
    /// Compare the declared mark categories independently of fitted probabilities.
    pub fn same_support(&self, other: &Self) -> bool {
        self.tail_start == other.tail_start
            && self.tail_offset == other.tail_offset
            && self.bins.len() == other.bins.len()
            && self.bins.iter().zip(&other.bins).all(|(a, b)| {
                (a.lower, a.upper, a.offset) == (b.lower, b.upper, b.offset)
            })
    }
    pub fn validate(&self) -> Result<()> {
        let mut mass = vec![self.tail_probability];
        if self.tail_start <= 0
            || !self.tail_success.is_finite()
            || self.tail_success <= 0.0
            || self.tail_success >= 1.0
        {
            return Err("invalid unbounded mark tail".into());
        }
        for (i, b) in self.bins.iter().enumerate() {
            if b.lower <= 0
                || b.upper < b.lower
                || b.upper >= self.tail_start
                || self.bins[..i]
                    .iter()
                    .any(|a| a.offset == b.offset && a.lower <= b.upper && b.lower <= a.upper)
            {
                return Err("overlapping/invalid mark bins".into());
            }
            mass.push(b.probability);
        }
        if (positive_mass(&mass)? - 1.0).abs() > 1e-10 {
            return Err("mark law is not normalized".into());
        }
        Ok(())
    }
    pub fn log_probability(&self, mark: &Mark) -> f64 {
        if mark.quantity >= self.tail_start && mark.offset == self.tail_offset {
            return self.tail_probability.ln()
                + self.tail_success.ln()
                + (mark.quantity - self.tail_start) as f64 * (-self.tail_success).ln_1p();
        }
        self.bins
            .iter()
            .find(|b| {
                b.offset == mark.offset && b.lower <= mark.quantity && mark.quantity <= b.upper
            })
            .map_or(f64::NEG_INFINITY, |b| {
                b.probability.ln() - ((b.upper - b.lower + 1) as f64).ln()
            })
    }
    /// P(offset, lower <= Q <= upper) for a validated physical mark law. None is
    /// an open-ended upper limit. Integrate each component before summing: the
    /// difference of two rounded tail CDFs can erase a positive sweep row.
    pub fn quantity_interval_mass(
        &self,
        offset: i64,
        lower: i64,
        upper: Option<i64>,
    ) -> Result<f64> {
        self.interval_mass(offset, lower, upper, false)
    }
    /// `quantity_interval_mass` for a partition cell deep in the geometric
    /// tail: a tail component whose exact value is below the f64 range
    /// (its rounded product is zero, < 5e-324) counts as 0 instead of
    /// refusing. The caller drops zero cells; what it omits per cell is
    /// below 5e-324, far below every mass tolerance of the release. A
    /// positive bin mass that underflows is still refused.
    pub fn quantity_interval_mass_below_range(
        &self,
        offset: i64,
        lower: i64,
        upper: Option<i64>,
    ) -> Result<f64> {
        self.interval_mass(offset, lower, upper, true)
    }
    fn interval_mass(
        &self,
        offset: i64,
        lower: i64,
        upper: Option<i64>,
        tail_below_range: bool,
    ) -> Result<f64> {
        if lower < 1 || upper.is_some_and(|hi| hi < lower) {
            return Err("invalid physical quantity interval".into());
        }
        let mut mass = 0.0;
        for b in self
            .bins
            .iter()
            .filter(|b| b.offset == offset && b.probability > 0.0)
        {
            let lo = lower.max(b.lower);
            let hi = upper.map_or(b.upper, |hi| b.upper.min(hi));
            if hi >= lo {
                let part = b.probability * ((hi - lo + 1) as f64 / (b.upper - b.lower + 1) as f64);
                if part == 0.0 {
                    return Err("positive finite mark mass underflows".into());
                }
                mass += part;
            }
        }
        let lo = lower.max(self.tail_start);
        if self.tail_offset == offset
            && self.tail_probability > 0.0
            && upper.is_none_or(|hi| lo <= hi)
        {
            let log_q = (-self.tail_success).ln_1p();
            let interval = upper.map_or(1.0, |hi| -(((hi - lo + 1) as f64) * log_q).exp_m1());
            let part =
                self.tail_probability * (((lo - self.tail_start) as f64) * log_q).exp() * interval;
            if part == 0.0 && !tail_below_range {
                return Err("positive geometric mark mass underflows".into());
            }
            mass += part;
        }
        if !mass.is_finite() {
            return Err("nonfinite physical mark interval mass".into());
        }
        Ok(mass)
    }
    /// Finite physical support, conditional on the current removable quantities.
    /// The geometric tail is integrated analytically, not clipped at a sample cap.
    pub fn bounded_mass(&self, bounds: &BTreeMap<i64, i64>) -> Result<f64> {
        self.validate()?;
        if bounds.values().any(|n| *n < 0) {
            return Err("negative mark support".into());
        }
        bounds
            .iter()
            .filter(|(_, hi)| **hi > 0)
            .try_fold(0.0, |mass, (&offset, &hi)| {
                Ok(mass + self.quantity_interval_mass(offset, 1, Some(hi))?)
            })
    }
    pub fn bounded_log_probability(&self, mark: &Mark, bounds: &BTreeMap<i64, i64>) -> Result<f64> {
        let mass = self.bounded_mass(bounds)?;
        if mass == 0.0
            || mark.quantity <= 0
            || mark.quantity > bounds.get(&mark.offset).copied().unwrap_or(0)
        {
            return Ok(f64::NEG_INFINITY);
        }
        Ok(self.log_probability(mark) - mass.ln())
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum EventKind {
    ConsumeBid,
    ConsumeAsk,
    AddBid,
    AddAsk,
    RemoveBid,
    RemoveAsk,
    ReferenceUp,
    ReferenceDown,
    MarkUp,
    MarkDown,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Channel {
    pub kind: EventKind,
    pub cap: f64,
    pub weights: Vec<f64>,
    pub mark_scale: f64,
    pub marks: MarkLaw,
}
impl Channel {
    pub(super) fn baseline(&self, features: &[f64]) -> Result<f64> {
        let predictor: f64 = self.weights.iter().zip(features).map(|(w, x)| w * x).sum();
        if !predictor.is_finite() {
            return Err("baseline linear predictor overflow".into());
        }
        Ok(self.cap * sigmoid(predictor))
    }

    pub fn excitation_strength(&self, lots: i64) -> Result<f64> {
        if lots < 1 || !self.mark_scale.is_finite() || self.mark_scale <= 0.0 {
            return Err("invalid excitation quantity or scale".into());
        }
        let q = lots as f64;
        let value = q / (q + self.mark_scale);
        if !value.is_finite() || value <= 0.0 {
            return Err("invalid excitation strength".into());
        }
        Ok(value)
    }

    /// Point approximation of the conditional mean excitation on a quantity cell.
    /// Each uniform bin uses at most 64 blocks. Within a block the concave
    /// excitation lies between its chord and its value at the mean quantity.
    /// The geometric tail uses the excitation at its lower endpoint.
    pub(super) fn conditional_excitation(&self, lower: i64, upper: Option<i64>) -> Result<f64> {
        if lower < 1 || upper.is_some_and(|hi| hi < lower) {
            return Err("invalid physical quantity interval".into());
        }
        let mut mass = 0.0;
        let mut weighted = 0.0;
        for bin in self.marks.bins.iter().filter(|bin| bin.offset == 0 && bin.probability > 0.0) {
            let mut lo = lower.max(bin.lower);
            let hi = upper.map_or(bin.upper, |hi| bin.upper.min(hi));
            if hi < lo {
                continue;
            }
            let count = hi - lo + 1;
            let total = bin.upper - bin.lower + 1;
            let part = bin.probability * (count as f64 / total as f64);
            if part == 0.0 {
                return Err("positive finite mark mass underflows".into());
            }
            let width = (count - 1) / 64 + 1;
            let mut mean = 0.0;
            loop {
                let end = lo.saturating_add(width - 1).min(hi);
                let left = self.excitation_strength(lo)?;
                let right = self.excitation_strength(end)?;
                let midpoint = lo as f64 + (end - lo) as f64 * 0.5;
                let chord = (left + right) * 0.5;
                let jensen = midpoint / (midpoint + self.mark_scale);
                mean += ((end - lo + 1) as f64 / count as f64) * (chord + jensen) * 0.5;
                if end == hi {
                    break;
                }
                lo = end + 1;
            }
            mass += part;
            weighted += part * mean;
        }
        let lo = lower.max(self.marks.tail_start);
        if self.marks.tail_offset == 0
            && self.marks.tail_probability > 0.0
            && upper.is_none_or(|hi| lo <= hi)
        {
            let log_survival = (-self.marks.tail_success).ln_1p();
            let survival = ((lo - self.marks.tail_start) as f64 * log_survival).exp();
            let fraction = upper.map_or(1.0, |hi| {
                -((hi - lo + 1) as f64 * log_survival).exp_m1()
            });
            let part = self.marks.tail_probability * survival * fraction;
            if part > 0.0 {
                mass += part;
                weighted += part * self.excitation_strength(lo)?;
            }
        }
        if mass == 0.0 {
            return Err("no mark mass in interval".into());
        }
        Ok(weighted / mass)
    }

    /// Bound |beta*g(q) - compiled_shift| for *every* q in the integer
    /// interval. None includes the limit at infinity, not a sample cutoff.
    pub fn excitation_error(
        &self,
        lo: i64,
        hi: Option<i64>,
        beta: f64,
        compiled_shift: f64,
    ) -> Result<f64> {
        use super::qvi::cell_enclosure::Interval;
        let residual = self
            .excitation_interval(lo, hi, beta)?
            .sub(Interval::point(compiled_shift))?;
        Ok(residual.lower.abs().max(residual.upper.abs()))
    }
    pub(crate) fn excitation_interval(
        &self,
        lo: i64,
        hi: Option<i64>,
        beta: f64,
    ) -> Result<super::qvi::cell_enclosure::Interval> {
        use super::qvi::cell_enclosure::Interval;
        if lo < 1
            || hi.is_some_and(|v| v < lo)
            || !beta.is_finite()
            || beta <= 0.0
            || !self.mark_scale.is_finite()
            || self.mark_scale <= 0.0
        {
            return Err("invalid excitation enclosure".into());
        }
        let strength = |n: i64| -> Result<Interval> {
            let q = crate::risk::integer_interval(i128::from(n));
            q.div_positive(q.add(Interval::point(self.mark_scale))?)
        };
        let range = Interval {
            lower: strength(lo)?.lower.max(0.0),
            upper: match hi {
                Some(n) => strength(n)?.upper.min(1.0),
                None => 1.0,
            },
        };
        range.mul(Interval::point(beta))
    }
}
/// Largest contiguous cell satisfying the declared error at the compiled
/// lower-end jump. Try the unbounded remainder first; finite cuts use
/// monotonicity, not iteration over every possible exchange quantity.
fn sweep_cell_end(
    channel: &Channel,
    beta: f64,
    lo: i64,
    hi: Option<i64>,
    tolerance: f64,
) -> Result<Option<i64>> {
    let shift = beta * channel.excitation_strength(lo)?;
    let fits =
        |end| -> Result<bool> { Ok(channel.excitation_error(lo, end, beta, shift)? <= tolerance) };
    if fits(hi)? {
        return Ok(hi);
    }
    if !fits(Some(lo))? {
        return Err("sweep jump tolerance below singleton floating point enclosure".into());
    }
    let mut left = lo;
    let mut right = hi.unwrap_or(i64::MAX);
    while left < right {
        let width = right - left;
        let mid = left + width / 2 + width % 2;
        if fits(Some(mid))? {
            left = mid;
        } else {
            right = mid - 1;
        }
    }
    Ok(Some(left))
}
/// A partition of the public trade mark, constructed once per generator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SweepCell {
    pub lower: i64,
    pub upper: Option<i64>,
    pub probability: f64,
}

pub(super) fn public_sweep_cells(
    parameters: &Parameters,
    receipt_edges: &[i64],
    tolerance: f64,
    limit: usize,
) -> Result<Vec<Vec<Vec<SweepCell>>>> {
    let mut channels = Vec::new();
    for channel in &parameters.channels {
        let mut bins = Vec::new();
        let mut count = 0usize;
        for bin in 0..=receipt_edges.len() {
            let mut lower = bin.checked_sub(1).map_or(1, |i| receipt_edges[i]);
            let upper = receipt_edges.get(bin).map(|edge| edge - 1);
            let mut cells = Vec::new();
            while upper.is_none_or(|end| lower <= end) {
                let end = sweep_cell_end(channel, parameters.beta[0], lower, upper, tolerance)?;
                let probability = channel
                    .marks
                    .quantity_interval_mass_below_range(0, lower, end)?;
                if probability > 0.0 {
                    if count == limit {
                        return Err("public sweep cells exceed physical row capacity".into());
                    }
                    cells.push(SweepCell {
                        lower,
                        upper: end,
                        probability,
                    });
                    count += 1;
                }
                if end == upper {
                    break;
                }
                lower = end
                    .and_then(|q| q.checked_add(1))
                    .ok_or("public sweep quantity overflow")?;
            }
            bins.push(cells);
        }
        channels.push(bins);
    }
    Ok(channels)
}

/// Unit convention (normalised kernel, final design §5.1):
///   phi_ejk(t) = A_ejk * beta_k * g * exp(-beta_k t),
///   h_jk(t+dt) = exp(-beta_k dt) h_jk(t) + beta_k * g(mark),
/// so mu and h are in 1/s, A and g = q/(q + mark_scale) are dimensionless,
/// beta is in 1/s, and the integrated kernel (branching matrix) is
///   `B_ej = sum_k A_ejk * E[g_j]`,
/// independent of beta. `validate` bounds the baseline over its full feature
/// domain by each channel's cap and certifies a subcritical sum_k A_ejk, an
/// upper bound of B because 0 <= g < 1. With finite initial memory these
/// provide a dominating non-explosive Hawkes process; they do not bound
/// instantaneous intensity on every path or prove coupled-book stationarity.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Parameters {
    pub beta: Vec<f64>,
    pub excitation: Vec<Vec<Vec<f64>>>,
    pub channels: Vec<Channel>,
}
impl Parameters {
    pub fn validate(&self, margin: f64, iterations: usize) -> Result<()> {
        let n = self.channels.len();
        if n == 0
            || self.beta.is_empty()
            || self.beta.iter().any(|b| !b.is_finite() || *b <= 0.0)
            || self.excitation.len() != n
            || self.channels[0].weights.is_empty()
        {
            return Err("invalid Hawkes dimensions".into());
        }
        for c in &self.channels {
            if !c.cap.is_finite()
                || c.cap <= 0.0
                || !c.mark_scale.is_finite()
                || c.mark_scale <= 0.0
                || c.weights.len() != self.channels[0].weights.len()
                || c.weights.iter().any(|w| !w.is_finite())
            {
                return Err("invalid bounded queue-reactive baseline".into());
            }
            c.marks.validate()?;
        }
        for row in &self.excitation {
            if row.len() != n
                || row.iter().any(|a| {
                    a.len() != self.beta.len() || a.iter().any(|v| !v.is_finite() || *v < 0.0)
                })
            {
                return Err("invalid excitation tensor".into());
            }
        }
        stability_certificate(&self.integrated()?, margin, iterations)?;
        Ok(())
    }
    /// Upper enclosure of the integrated dominating kernel, not a rounded
    /// point estimate. The full excitation tensor must be covered by M2.
    pub fn integrated(&self) -> Result<Vec<Vec<f64>>> {
        self.excitation
            .iter()
            .map(|r| {
                r.iter()
                    .map(|a| {
                        a.iter()
                            .try_fold(0.0, |sum, &v| nonnegative_add_upper(sum, v))
                    })
                    .collect()
            })
            .collect()
    }
    pub fn baseline(&self, features: &[f64]) -> Result<Vec<f64>> {
        if features.len() != self.channels[0].weights.len()
            || features.iter().any(|v| !v.is_finite())
        {
            return Err("feature schema mismatch".into());
        }
        self.channels
            .iter()
            .map(|channel| channel.baseline(features))
            .collect()
    }
}
/// The parts of a Hawkes law that define the meaning of its accumulated
/// memory. Changing an intensity coefficient does not change h, but changing
/// beta, event-channel order or g(q)'s scale requires causal reconstruction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MemoryBasis {
    pub beta: Vec<f64>,
    pub channels: Vec<(EventKind, f64)>,
}
impl MemoryBasis {
    fn of(p: &Parameters) -> Self {
        Self {
            beta: p.beta.clone(),
            channels: p.channels.iter().map(|c| (c.kind, c.mark_scale)).collect(),
        }
    }
    fn matches(&self, p: &Parameters) -> bool {
        self.beta == p.beta
            && self.channels.len() == p.channels.len()
            && self
                .channels
                .iter()
                .zip(&p.channels)
                .all(|((kind, scale), c)| *kind == c.kind && *scale == c.mark_scale)
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Memory {
    pub time: f64,
    pub h: Vec<Vec<f64>>,
    /// Required on restoration; dimension equality alone is not compatibility.
    pub basis: MemoryBasis,
}
/// Most consecutive evaluations change the order portfolio or the allocation
/// of a public mark while the external market inputs remain identical.
struct PublicRates {
    parameters: super::shared::Shared<Parameters>,
    memory: Vec<Vec<f64>>,
    features: Vec<f64>,
    rates: Vec<f64>,
}

thread_local! {
    static LAST_PUBLIC_RATES: std::cell::RefCell<Option<PublicRates>> = const { std::cell::RefCell::new(None) };
}

pub(super) fn public_channel_rate(
    parameters: &super::shared::Shared<Parameters>,
    memory: Vec<Vec<f64>>,
    features: Vec<f64>,
    channel: usize,
) -> Result<f64> {
    LAST_PUBLIC_RATES.with_borrow_mut(|last| {
        if let Some(previous) = last
            && previous.parameters.same(parameters)
            && previous.memory == memory
            && previous.features == features
        {
            return previous.rates.get(channel).copied().ok_or_else(|| "unknown Hawkes channel".into());
        }
        let rates = Memory::rates_at(parameters, &memory, &features)?;
        let rate = *rates.get(channel).ok_or("unknown Hawkes channel")?;
        *last = Some(PublicRates { parameters: parameters.clone(), memory, features, rates });
        Ok(rate)
    })
}

impl Memory {
    pub fn validate(&self, p: &Parameters) -> Result<()> {
        if !self.time.is_finite()
            || !self.basis.matches(p)
            || p.beta.is_empty()
            || p.beta.iter().any(|b| !b.is_finite() || *b <= 0.0)
            || self.h.len() != p.channels.len()
            || self
                .h
                .iter()
                .any(|h| h.len() != p.beta.len() || h.iter().any(|v| !v.is_finite() || *v < 0.0))
        {
            return Err("invalid memory/time or kernel version".into());
        }
        Ok(())
    }
    pub fn empty(p: &Parameters, time: f64) -> Result<Self> {
        Self::from_state(p, time, vec![vec![0.0; p.beta.len()]; p.channels.len()])
    }
    /// Bind coordinates to the already validated model that produced them.
    /// A checkpoint must deserialize its existing basis and validate it;
    /// calling this constructor with a new beta is not a migration proof.
    pub fn from_state(p: &Parameters, time: f64, h: Vec<Vec<f64>>) -> Result<Self> {
        let memory = Self {
            time,
            h,
            basis: MemoryBasis::of(p),
        };
        memory.validate(p)?;
        Ok(memory)
    }
    pub fn advance(&mut self, p: &Parameters, time: f64) -> Result<()> {
        self.validate(p)?;
        if !time.is_finite() || time < self.time {
            return Err("invalid memory/time or kernel version".into());
        }
        let dt = time - self.time;
        self.apply_decay(time, p.beta.iter().map(|beta| (-beta * dt).exp()));
        Ok(())
    }

    fn apply_decay(&mut self, end: f64, decay: impl Iterator<Item = f64>) {
        for (basis, factor) in decay.enumerate() {
            for channel in &mut self.h {
                channel[basis] *= factor;
            }
        }
        self.time = end;
    }
    pub fn rates(&self, p: &Parameters, features: &[f64]) -> Result<Vec<f64>> {
        self.rates_from_baseline(p, p.baseline(features)?)
    }
    /// Use the same baseline as the compensator when evaluating its endpoint.
    pub(super) fn rates_from_baseline(
        &self,
        p: &Parameters,
        baseline: Vec<f64>,
    ) -> Result<Vec<f64>> {
        self.validate(p)?;
        Self::excited_rates(p, &self.h, baseline)
    }
    /// The checks `from_state(p, 0.0, h)` makes on coordinates bound to the
    /// basis of `p`, without building that basis.
    pub fn validate_coordinates(p: &Parameters, h: &[Vec<f64>]) -> Result<()> {
        if p.beta.is_empty()
            || p.beta.iter().any(|b| !b.is_finite() || *b <= 0.0)
            || h.len() != p.channels.len()
            || h
                .iter()
                .any(|h| h.len() != p.beta.len() || h.iter().any(|v| !v.is_finite() || *v < 0.0))
        {
            return Err("invalid memory/time or kernel version".into());
        }
        Ok(())
    }
    /// `from_state(p, 0.0, h)?.rates(p, features)` without building the
    /// memory: the same values and errors.
    pub fn rates_at(p: &Parameters, h: &[Vec<f64>], features: &[f64]) -> Result<Vec<f64>> {
        Self::validate_coordinates(p, h)?;
        Self::excited_rates(p, h, p.baseline(features)?)
    }
    fn excited_rates(p: &Parameters, h: &[Vec<f64>], mut out: Vec<f64>) -> Result<Vec<f64>> {
        if out.len() != p.channels.len() {
            return Err("baseline channel dimension differs from the intensity law".into());
        }
        for (e, r) in p.excitation.iter().enumerate() {
            for (j, a) in r.iter().enumerate() {
                for (k, v) in a.iter().enumerate() {
                    out[e] += v * h[j][k];
                }
            }
        }
        if out.iter().any(|v| !v.is_finite() || *v < 0.0) {
            return Err("intensity overflow".into());
        }
        Ok(out)
    }
    pub fn integrated_rate(&self, p: &Parameters, features: &[f64], end: f64) -> Result<f64> {
        self.integrated_rate_enabled(p, features, end, &vec![true; p.channels.len()])
    }
    pub fn integrated_rate_enabled(
        &self,
        p: &Parameters,
        features: &[f64],
        end: f64,
        enabled: &[bool],
    ) -> Result<f64> {
        self.validate(p)?;
        if !end.is_finite() || end < self.time || enabled.len() != p.channels.len() {
            return Err("invalid exposure interval".into());
        }
        let dt = end - self.time;
        let mut v = p
            .baseline(features)?
            .iter()
            .zip(enabled)
            .filter(|(_, on)| **on)
            .map(|(v, _)| *v)
            .sum::<f64>()
            * dt;
        let integrals: Vec<_> = p.beta.iter().map(|beta| -(-beta * dt).exp_m1()).collect();
        for (row, on) in p.excitation.iter().zip(enabled) {
            if *on {
                v = self.integrate_excitation(p, row, |basis| integrals[basis], v);
            }
        }
        if !v.is_finite() {
            return Err("integrated intensity overflow".into());
        }
        Ok(v)
    }
    fn integrate_excitation(
        &self,
        p: &Parameters,
        row: &[Vec<f64>],
        integral: impl Fn(usize) -> f64,
        mut value: f64,
    ) -> f64 {
        for (j, a) in row.iter().enumerate() {
            for (k, x) in a.iter().enumerate() {
                value += x * self.h[j][k] * integral(k) / p.beta[k];
            }
        }
        value
    }

    /// Integrate each channel over the same interval using one baseline and decay basis.
    pub fn channel_compensators(&self, p: &Parameters, features: &[f64], end: f64) -> Result<Vec<f64>> {
        let mut values = p.baseline(features)?;
        self.channel_compensators_into(p, end, &mut values)?;
        Ok(values)
    }

    /// Reuse a baseline evaluated under the same law and left-limit features.
    fn channel_compensators_into(
        &self,
        p: &Parameters,
        end: f64,
        values: &mut [f64],
    ) -> Result<()> {
        self.validate(p)?;
        if !end.is_finite() || end < self.time {
            return Err("invalid exposure interval".into());
        }
        let dt = end - self.time;
        let integrals: Vec<_> = p.beta.iter().map(|beta| -(-beta * dt).exp_m1()).collect();
        for (value, row) in values.iter_mut().zip(&p.excitation) {
            *value = self.integrate_excitation(p, row, |basis| integrals[basis], *value * dt);
            if !value.is_finite() {
                return Err("integrated intensity overflow".into());
            }
        }
        Ok(())
    }

    /// Use the same interval for the left-state compensator and the
    /// endpoint memory. Compute exp and expm1 once per decay basis.
    pub(super) fn compensate_and_advance(
        &mut self,
        p: &Parameters,
        end: f64,
        baseline: &mut [f64],
    ) -> Result<()> {
        self.validate(p)?;
        if !end.is_finite() || end < self.time || baseline.len() != p.channels.len() {
            return Err("invalid exposure interval".into());
        }
        let dt = end - self.time;
        let factors: Vec<_> = p.beta.iter().map(|beta| {
            let exponent = -beta * dt;
            (exponent.exp(), -exponent.exp_m1())
        }).collect();
        for (value, row) in baseline.iter_mut().zip(&p.excitation) {
            *value = self.integrate_excitation(p, row, |basis| factors[basis].1, *value * dt);
            if !value.is_finite() {
                return Err("integrated intensity overflow".into());
            }
        }
        self.apply_decay(end, factors.into_iter().map(|(decay, _)| decay));
        Ok(())
    }

    pub fn excite(&mut self, p: &Parameters, event: usize, mark: &Mark) -> Result<()> {
        self.validate(p)?;
        let c = p.channels.get(event).ok_or("unknown event channel")?;
        let g = c.excitation_strength(mark.quantity)?;
        for (h, b) in self.h[event].iter_mut().zip(&p.beta) {
            *h += b * g;
            if !h.is_finite() {
                return Err("memory overflow".into());
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExactEvent {
    pub time: f64,
    pub channel: usize,
    pub mark: Mark,
    pub features_after: Vec<f64>,
    #[serde(default)]
    pub mark_context_after: Option<MarkContext>,
}
/// Memory at `origin` conditional on the recorded pre-window history:
///   h_jk(origin) = sum_{t_i < origin, channel j} beta_k g_i exp(-beta_k (origin - t_i)).
/// `warmup` events only excite; they never enter the likelihood. History before
/// the first warm-up record is still omitted; its contribution to h decays as
/// exp(-beta_min * (origin - first warm-up time)), so the warm-up must span
/// many 1/beta_min (or the window must genuinely start from rest).
fn warmed_memory(p: &Parameters, origin: f64, warmup: &[ExactEvent]) -> Result<Memory> {
    let start = warmup.first().map_or(origin, |e| e.time);
    let mut memory = Memory::empty(p, start)?;
    for e in warmup {
        if !e.time.is_finite() || e.time < memory.time || e.time >= origin {
            return Err("warm-up events must be ordered and strictly before the window".into());
        }
        memory.advance(p, e.time)?;
        memory.excite(p, e.channel, &e.mark)?;
    }
    memory.advance(p, origin)?;
    Ok(memory)
}

/// Score the recorded events with predictable intensities and exact compensation
/// along the covariate path. The supplied prefix warms memory before the window.
pub(super) fn exact_nll_covariates(
    p: &Parameters,
    initial_features: &[f64],
    origin: f64,
    end: f64,
    warmup: &[ExactEvent],
    events: &[ExactEvent],
    changes: &[(f64, Vec<f64>)],
    initial_context: Option<&MarkContext>,
) -> Result<f64> {
    p.validate(0.0, 10000)?;
    if changes.windows(2).any(|w| w[1].0 < w[0].0)
        || changes.iter().any(|(t, f)| {
            !t.is_finite() || *t < origin || *t > end || f.len() != initial_features.len()
        })
    {
        return Err("invalid covariate changes".into());
    }
    let mut next_change = 0usize;
    let mut context = initial_context.cloned().unwrap_or_else(|| MarkContext {
        bounds: vec![None; p.channels.len()],
    });
    let mut memory = warmed_memory(p, origin, warmup)?;
    let mut features = initial_features.to_vec();
    // Left-limit baseline features of the current timestamp batch.
    let mut batch_features = features.clone();
    let mut pending: Vec<(usize, Mark)> = Vec::new();
    let mut nll = 0.0;
    for event in events {
        if event.time > end {
            return Err("training event after cutoff".into());
        }
        if event.time < memory.time {
            return Err("training events are not time ordered".into());
        }
        // Covariate changes strictly before this event.
        while let Some((at, new)) = changes.get(next_change)
            && *at < event.time
        {
            if *at > memory.time {
                for (channel, mark) in pending.drain(..) {
                    memory.excite(p, channel, &mark)?;
                }
                let enabled = context.enabled(p)?;
                nll += memory.integrated_rate_enabled(p, &features, *at, &enabled)?;
                memory.advance(p, *at)?;
            }
            features = new.clone();
            batch_features = features.clone();
            next_change += 1;
        }
        if event.time > memory.time {
            // Time moves strictly forward: the previous batch now excites.
            for (channel, mark) in pending.drain(..) {
                memory.excite(p, channel, &mark)?;
            }
            let enabled = context.enabled(p)?;
            nll += memory.integrated_rate_enabled(p, &features, event.time, &enabled)?;
            memory.advance(p, event.time)?;
            batch_features = features.clone();
        }
        if event.mark.quantity <= 0 || event.channel >= p.channels.len() {
            return Err("invalid event mark".into());
        }
        // Origin events condition memory. The first covariate is already
        // observed at the origin, so it cannot score an event at that instant.
        if event.time > origin {
            let rate = memory.rates(p, &batch_features)?[event.channel];
            // Mark support is physical and sequential (a tied cancellation
            // cannot remove liquidity an earlier tied record already removed).
            let mark_log_probability = context.log_probability(p, event.channel, &event.mark)?;
            if rate <= 0.0 || !mark_log_probability.is_finite() {
                return Err("unsupported event in likelihood".into());
            }
            nll -= rate.ln() + mark_log_probability;
        }
        pending.push((event.channel, event.mark.clone()));
        features = event.features_after.clone();
        context = event
            .mark_context_after
            .clone()
            .unwrap_or_else(|| MarkContext {
                bounds: vec![None; p.channels.len()],
            });
    }
    for (channel, mark) in pending.drain(..) {
        memory.excite(p, channel, &mark)?;
    }
    for (at, new) in &changes[next_change..] {
        if *at > memory.time {
            let enabled = context.enabled(p)?;
            nll += memory.integrated_rate_enabled(p, &features, *at, &enabled)?;
            memory.advance(p, *at)?;
        }
        features = new.clone();
    }
    nll += memory.integrated_rate_enabled(p, &features, end, &context.enabled(p)?)?;
    Ok(nll)
}

/// Per-channel support is the physical external quantity by signed tick offset
/// (cancellations) or the legal-offset indicator (additions, quantity bound
/// i64::MAX on a legal offset, 0 otherwise). None denotes the original
/// unbounded law and is forbidden for cancellation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkContext {
    pub bounds: Vec<Option<BTreeMap<i64, i64>>>,
}
impl MarkContext {
    pub fn enabled(&self, p: &Parameters) -> Result<Vec<bool>> {
        if self.bounds.len() != p.channels.len() {
            return Err("mark context dimensions".into());
        }
        self.bounds
            .iter()
            .zip(&p.channels)
            .map(|(bound, c)| match (bound, c.kind) {
                (
                    Some(b),
                    EventKind::RemoveBid
                    | EventKind::RemoveAsk
                    | EventKind::AddBid
                    | EventKind::AddAsk,
                ) => Ok(c.marks.bounded_mass(b)? > 0.0),
                (None, EventKind::RemoveBid | EventKind::RemoveAsk) => {
                    Err("cancellation requires physical mark context".into())
                }
                // An addition without book context asserts that every offset
                // of its law is legal (e.g. joining the best quote only).
                (None, _) => Ok(true),
                (Some(_), _) => Err("unexpected bounded mark channel".into()),
            })
            .collect()
    }
    pub fn log_probability(&self, p: &Parameters, channel: usize, mark: &Mark) -> Result<f64> {
        self.enabled(p)?;
        let c = p.channels.get(channel).ok_or("unknown mark channel")?;
        match &self.bounds[channel] {
            Some(b) => c.marks.bounded_log_probability(mark, b),
            None => Ok(c.marks.log_probability(mark)),
        }
    }
}

#[cfg(test)]
mod conditional_mark_tests {
    use super::*;

    #[test]
    fn joint_decay_preserves_compensator_and_endpoint() {
        let channel = Channel {
            kind: EventKind::ConsumeAsk,
            cap: 2.0,
            weights: vec![0.1],
            mark_scale: 10.0,
            marks: MarkLaw {
                bins: vec![],
                tail_start: 1,
                tail_probability: 1.0,
                tail_success: 0.5,
                tail_offset: 0,
            },
        };
        let law = Parameters {
            beta: vec![0.5, 500.0],
            excitation: vec![
                vec![vec![0.1, 0.2], vec![0.1, 0.0]],
                vec![vec![0.0, 0.3], vec![0.2, 0.1]],
            ],
            channels: vec![channel.clone(), Channel { kind: EventKind::ConsumeBid, ..channel }],
        };
        let memory = Memory::from_state(&law, 0.0, vec![vec![3.0, 4.0], vec![1.0, 2.0]]).unwrap();
        for end in [0.0, 1e-9, 0.4, 60.0] {
            let mut reference = memory.clone();
            let expected = reference.channel_compensators(&law, &[1.0], end).unwrap();
            reference.advance(&law, end).unwrap();

            let mut combined = memory.clone();
            let mut baseline = law.baseline(&[1.0]).unwrap();
            combined.compensate_and_advance(&law, end, &mut baseline).unwrap();
            assert_eq!(baseline, expected);
            assert_eq!(combined.h, reference.h);
            assert_eq!(combined.time, reference.time);
        }
    }

    #[test]
    fn singleton_inside_bin_uses_its_actual_quantity() {
        let channel = Channel {
            kind: EventKind::ConsumeAsk,
            cap: 1.0,
            weights: vec![0.0],
            mark_scale: 4.0,
            marks: MarkLaw {
                bins: vec![MarkBin { lower: 1, upper: 8, offset: 0, probability: 0.5 }],
                tail_start: 9,
                tail_probability: 0.5,
                tail_success: 0.5,
                tail_offset: 0,
            },
        };
        let strength = channel.excitation_strength(4).unwrap();
        assert_eq!(channel.conditional_excitation(4, Some(4)).unwrap(), strength);

        let expected = channel.excitation_strength(9).unwrap();
        assert_eq!(channel.conditional_excitation(9, None).unwrap(), expected);
    }
}
