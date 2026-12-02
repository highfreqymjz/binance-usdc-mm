//! The one reward vector of a random step (final design §8.2):
//! Maker notional, self-financing economic wealth change, running risk and
//! resource consumption, each over the same step and as an enclosure.
use super::interval::Interval;
use crate::Result;
use serde::{Deserialize, Serialize};

/// Resource dimensions of `ValueVector::resources`, in order.
pub const RESOURCE_DIMENSIONS: &[&str] = &["venue_requests", "capital_money_seconds"];
pub const RESOURCE_COUNT: usize = 2;
pub const REQUESTS: usize = 0;
pub const CAPITAL_SECONDS: usize = 1;
pub type ResourceVector = [Interval; RESOURCE_COUNT];

/// Use a positive midpoint as estimated advantage while retaining both bounds.
pub(crate) fn positive_advantage_admitted(advantage: Interval) -> bool {
    advantage.validate().is_ok() && advantage.midpoint() > 0.0
}

/// A vector of enclosures: Maker notional (money), economic profit
/// (money), running risk (money², integrated inventory-weighted Mark variance rate) and the resources
/// of [`RESOURCE_DIMENSIONS`] in their own units.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueVector {
    pub maker_notional: Interval,
    pub profit: Interval,
    pub running_risk: Interval,
    pub resources: ResourceVector,
}
impl ValueVector {
    /// Mix borrowed branch values without constructing a temporary owned
    /// branch vector. The iterator must be cloneable because every component
    /// is enclosed with the same conditional probability set.
    pub fn conditional_mixture_iter<'a, I>(branches: I) -> Result<Self>
    where
        I: Iterator<Item = (Interval, &'a Self)> + Clone,
    {
        Self::conditional_mixture_with(branches, &mut MixtureScratch::default())
    }

    pub(super) fn conditional_mixture_with<'a, I>(branches: I, scratch: &mut MixtureScratch) -> Result<Self>
    where
        I: Iterator<Item = (Interval, &'a Self)> + Clone,
    {
        validate_mixture_mass_iter(branches.clone())?;
        for (_, value) in branches.clone() {
            value.validate()?;
        }
        Self::validated_conditional_mixture(branches, scratch)
    }

    pub(super) fn conditional_command_mixture(
        branches: &[(usize, Interval, Self)],
        scratch: &mut MixtureScratch,
        work: &mut dyn super::inventory::SolverWork,
    ) -> Result<Self> {
        let mixed = Self::conditional_mixture_with(
            branches.iter().map(|(_, probability, value)| (*probability, value)), scratch,
        )?;
        let maximum = branches.iter().map(|(lots, _, _)| *lots).max().unwrap_or(0);
        if maximum == 0 {
            return Ok(mixed);
        }
        let mut constrain = |initial, component: fn(&Self) -> Interval| {
            scratch.constrain_command_fills(initial, maximum, branches.iter().map(
                |(lots, mass, value)| (*lots, *mass, component(value)),
            ), work)
        };
        Ok(Self {
            maker_notional: constrain(mixed.maker_notional, |v| v.maker_notional)?,
            profit: constrain(mixed.profit, |v| v.profit)?,
            running_risk: constrain(mixed.running_risk, |v| v.running_risk)?,
            resources: [
                constrain(mixed.resources[REQUESTS], |v| v.resources[REQUESTS])?,
                constrain(mixed.resources[CAPITAL_SECONDS], |v| v.resources[CAPITAL_SECONDS])?,
            ],
        })
    }

    /// The same mixture for callers that already validated the probability
    /// mass of this exact branch law and every branch value.
    pub(super) fn validated_conditional_mixture<'a, I>(branches: I, scratch: &mut MixtureScratch) -> Result<Self>
    where
        I: Iterator<Item = (Interval, &'a Self)> + Clone,
    {
        let mut supported = branches.clone().filter(|(p, _)| p.upper > 0.0);
        let first = supported.next().ok_or("conditional mixture has no supported outcome")?;
        let mut binary = None;
        match (supported.next(), supported.next()) {
            (None, _) => return Ok(first.1.clone()),
            (Some((p, second)), None) => {
                binary = Some((BinaryMixture::new(first.0, p)?, first.1, second));
            }
            _ => {}
        }
        let mut mix = |component: &dyn Fn(&Self) -> Interval| {
            match binary {
                Some((weights, left, right)) => weights.enclose(component(left), component(right)),
                None => scratch.mix(branches.clone(), component),
            }
        };
        Ok(Self {
            maker_notional: mix(&|value| value.maker_notional)?,
            profit: mix(&|value| value.profit)?,
            running_risk: mix(&|value| value.running_risk)?,
            resources: [
                mix(&|value| value.resources[REQUESTS])?,
                mix(&|value| value.resources[CAPITAL_SECONDS])?,
            ],
        })
    }

    pub fn zero() -> Self {
        let zero = Interval::point(0.0);
        Self {
            maker_notional: zero,
            profit: zero,
            running_risk: zero,
            resources: [zero; RESOURCE_COUNT],
        }
    }
    pub fn validate(&self) -> Result<()> {
        self.maker_notional.validate()?;
        self.profit.validate()?;
        self.running_risk.validate()?;
        for resource in &self.resources {
            resource.validate()?;
        }
        Ok(())
    }
    /// Every operand interval is validated by the interval operation itself.
    fn combine(&self, other: &Self, op: fn(Interval, Interval) -> Result<Interval>) -> Result<Self> {
        Ok(Self {
            maker_notional: op(self.maker_notional, other.maker_notional)?,
            profit: op(self.profit, other.profit)?,
            running_risk: op(self.running_risk, other.running_risk)?,
            resources: [
                op(self.resources[REQUESTS], other.resources[REQUESTS])?,
                op(self.resources[CAPITAL_SECONDS], other.resources[CAPITAL_SECONDS])?,
            ],
        })
    }
    pub fn add(&self, other: &Self) -> Result<Self> {
        self.combine(other, Interval::add)
    }
    pub fn sub(&self, other: &Self) -> Result<Self> {
        self.combine(other, Interval::sub)
    }
    /// How far this enclosure leaves `enclosure`, per component: the
    /// widening of `enclosure` that makes it contain this one, as a
    /// zero-containing interval [min(0, lower − lower'), max(0, upper − upper')].
    pub(super) fn escape(&self, enclosure: &Self) -> Result<Self> {
        self.combine(enclosure, |inner, outer| {
            let low = Interval::point(inner.lower).sub(Interval::point(outer.lower))?.lower.min(0.0);
            let high = Interval::point(inner.upper).sub(Interval::point(outer.upper))?.upper.max(0.0);
            Interval::new(low, high)
        })
    }
    pub(super) fn intersect(&self, other: &Self) -> Result<Self> {
        // `clamp` validates only its receiver.
        other.validate()?;
        self.combine(other, |left, right| left.clamp(right.lower, right.upper))
    }
    /// `Interval::mul` validates each component and the factor.
    pub fn scale(&self, factor: Interval) -> Result<Self> {
        Ok(Self {
            maker_notional: self.maker_notional.mul(factor)?,
            profit: self.profit.mul(factor)?,
            running_risk: self.running_risk.mul(factor)?,
            resources: [
                self.resources[REQUESTS].mul(factor)?,
                self.resources[CAPITAL_SECONDS].mul(factor)?,
            ],
        })
    }
    /// The componentwise hull of two enclosures.
    pub fn hull(&self, other: &Self) -> Result<Self> {
        self.validate()?;
        other.validate()?;
        Ok(Self {
            maker_notional: self.maker_notional.hull(other.maker_notional),
            profit: self.profit.hull(other.profit),
            running_risk: self.running_risk.hull(other.running_risk),
            resources: [
                self.resources[REQUESTS].hull(other.resources[REQUESTS]),
                self.resources[CAPITAL_SECONDS].hull(other.resources[CAPITAL_SECONDS]),
            ],
        })
    }
}


pub(super) fn conditional_interval_mixture(branches: &[(Interval, Interval)]) -> Result<Interval> {
    conditional_interval_mixture_iter(branches.iter().copied())
}

pub(super) fn conditional_interval_mixture_iter<I>(branches: I) -> Result<Interval>
where
    I: Iterator<Item = (Interval, Interval)> + Clone,
{
    MixtureScratch::default().interval(branches)
}

#[derive(Default)]
pub(super) struct MixtureScratch {
    endpoints: Vec<(Interval, f64)>,
    suffix_mass: Vec<f64>,
    fill_levels: Vec<(f64, Option<Interval>)>,
}

impl MixtureScratch {
    /// Intersect an ordinary outcome mixture with the cumulative structural
    /// fill caps. A positive outcome's upper mass is the tail cap of its
    /// generation at that quantity. Generations are mutually exclusive in
    /// a public row, so the sum at k bounds P(F >= k). The running extrema
    /// of value over fills 0..k give monotone envelopes whose expectations
    /// telescope against these caps.
    pub(super) fn constrain_command_fills(
        &mut self,
        mixed: Interval,
        maximum: usize,
        branches: impl Iterator<Item = (usize, Interval, Interval)>,
        work: &mut dyn super::inventory::SolverWork,
    ) -> Result<Interval> {
        if maximum == 0 {
            return Ok(mixed);
        }
        let levels = maximum.checked_add(1).ok_or("command fill levels overflow")?;
        work.charge(levels.saturating_mul(8))?;
        self.fill_levels.clear();
        if levels > self.fill_levels.capacity() {
            super::inventory::reserve_solver_items::<(f64, Option<Interval>)>(work, levels)?;
            self.fill_levels.try_reserve_exact(levels)
                .map_err(|error| format!("command fill levels allocation failed: {error}"))?;
        }
        self.fill_levels.resize(levels, (0.0, None));
        for (lots, mass, value) in branches.filter(|(_, mass, _)| mass.upper > 0.0) {
            let (upper, bound) = self.fill_levels.get_mut(lots)
                .ok_or("command branch exceeds its structural fill domain")?;
            *upper = Interval::point(*upper).add(Interval::point(mass.upper))?.upper.min(1.0);
            *bound = Some(bound.map_or(value, |prior| prior.hull(value)));
        }
        let Some(mut envelope) = self.fill_levels[0].1 else { return Ok(mixed) };
        let mut mean = envelope;
        let mut previous_cap = 1.0_f64;
        for &(upper, bound) in &self.fill_levels[1..] {
            let cap = upper.min(previous_cap);
            if let Some(bound) = bound {
                let next = envelope.hull(bound);
                let down = Interval::point(next.lower).sub(Interval::point(envelope.lower))?;
                let up = Interval::point(next.upper).sub(Interval::point(envelope.upper))?;
                mean = mean.add(Interval::new(down.lower, up.upper)?.scale(cap)?)?;
                envelope = next;
            }
            previous_cap = cap;
        }
        mixed.clamp(mean.lower, mean.upper)
    }

    /// Subtract conditional values before optimizing their common public law.
    pub(super) fn difference<I>(&mut self, branches: I) -> Result<Interval>
    where
        I: Iterator<Item = (Interval, Interval, Interval)> + Clone,
    {
        validate_mixture_mass_iter(branches.clone().map(|(p, left, _)| (p, left)))?;
        let count = branches.clone().count();
        let mut support: Option<Interval> = None;
        self.endpoints.clear();
        self.endpoints.reserve_exact(count);
        self.suffix_mass.reserve_exact(count.saturating_sub(self.suffix_mass.len()));
        for (probability, left, right) in branches.clone() {
            let difference = left.sub(right)?;
            if probability.upper > 0.0 {
                support = Some(support.map_or(difference, |prior| prior.hull(difference)));
                self.endpoints.push((probability, difference.lower));
            }
        }
        let support = support.ok_or("conditional mixture has no supported outcome")?;
        self.suffix_mass.resize(self.endpoints.len(), 0.0);
        let lower = minimum_mixture(&mut self.endpoints, &mut self.suffix_mass)?;
        self.endpoints.clear();
        for (probability, left, right) in branches {
            if probability.upper > 0.0 {
                self.endpoints.push((probability, -left.sub(right)?.upper));
            }
        }
        let upper = -minimum_mixture(&mut self.endpoints, &mut self.suffix_mass)?;
        Interval::new(lower.max(support.lower), upper.min(support.upper))
    }

    /// Range of the renewal-reward ratio E[a]/E[b] over one review law: the
    /// row masses vary within their intervals (summing to one), each row's
    /// reward a and duration b within theirs, b > 0. Bounding the mixtures
    /// of a and b separately and dividing pairs a mass assignment that
    /// maximizes the reward with another that minimizes the duration; the
    /// ratio is bounded jointly instead. For each lambda,
    /// max E[a - lambda b] <= 0 exactly when every ratio is at most lambda
    /// (Dinkelbach). Bisection keeps rigorous brackets, to a relative width of
    /// 1e-4 (the ratio's own interval is far wider): the upper end is a
    /// lambda whose outward-rounded maximum is at most zero, the lower end
    /// one whose outward-rounded minimum is at least zero.
    pub(crate) fn ratio(&mut self, rows: &[(Interval, Interval, Interval)]) -> Result<Interval> {
        let supported = || rows.iter().filter(|(p, _, _)| p.upper > 0.0);
        if supported().clone().next().is_none() {
            return Err("renewal ratio has no supported row".into());
        }
        let mut reward = 0.0_f64;
        for (_, a, b) in supported() {
            a.validate()?;
            b.validate()?;
            if b.lower < 0.0 {
                return Err("renewal ratio needs nonnegative durations".into());
            }
            reward = reward.max(a.lower.abs().max(a.upper.abs()));
        }
        // |E[a]/E[b]| <= max|a| / min E[b]; rows may have zero duration as
        // long as every admissible mass assignment has a positive mean.
        let shortest = self.interval(rows.iter().map(|&(p, _, b)| (p, b)))?.lower;
        if shortest <= 0.0 {
            return Err("renewal ratio needs a positive expected duration".into());
        }
        let bound = Interval::point(reward).div_positive(Interval::point(shortest))?.scale(2.0)?
            .upper.max(f64::MIN_POSITIVE);
        // excess(lambda, upper side): the outward bound of max/min E[a - lambda b].
        let mut excess = |lambda: f64, upper: bool| -> Result<f64> {
            let mut branches = Vec::with_capacity(rows.len());
            for &(p, a, b) in rows {
                // For the maximum the largest reward and, at lambda >= 0, the
                // shortest duration; mirrored for the minimum.
                let (numerator, duration) = if upper {
                    (a.upper, if lambda >= 0.0 { b.lower } else { b.upper })
                } else {
                    (a.lower, if lambda >= 0.0 { b.upper } else { b.lower })
                };
                let value = Interval::point(numerator)
                    .sub(Interval::point(lambda).mul(Interval::point(duration))?)?;
                branches.push((p, value));
            }
            let mixed = self.interval(branches.iter().copied())?;
            Ok(if upper { mixed.upper } else { mixed.lower })
        };
        // Upper end: smallest lambda with max E[a - lambda b] <= 0.
        let (mut below, mut above) = (-bound, bound);
        if excess(above, true)? > 0.0 {
            return Err("renewal ratio exceeds its reward scale".into());
        }
        for _ in 0..64 {
            let middle = below + (above - below) * 0.5;
            if middle <= below || middle >= above { break }
            if excess(middle, true)? <= 0.0 { above = middle } else { below = middle }
            if above - below <= 1e-4 * above.abs().max(below.abs()).max(f64::MIN_POSITIVE) { break }
        }
        let upper = above;
        // Lower end: largest lambda with min E[a - lambda b] >= 0.
        let (mut below, mut above) = (-bound, bound);
        if excess(below, false)? < 0.0 {
            return Err("renewal ratio falls below its reward scale".into());
        }
        for _ in 0..64 {
            let middle = below + (above - below) * 0.5;
            if middle <= below || middle >= above { break }
            if excess(middle, false)? >= 0.0 { below = middle } else { above = middle }
            if above - below <= 1e-4 * above.abs().max(below.abs()).max(f64::MIN_POSITIVE) { break }
        }
        Interval::new(below.min(upper), upper)
    }

    pub(super) fn interval<I>(&mut self, branches: I) -> Result<Interval>
    where
        I: Iterator<Item = (Interval, Interval)> + Clone,
    {
        validate_mixture_mass_iter(branches.clone())?;
        for (_, value) in branches.clone() {
            value.validate()?;
        }
        let mut supported = branches.clone().filter(|(p, _)| p.upper > 0.0);
        let (p, left) = supported.next().ok_or("conditional mixture has no supported outcome")?;
        match (supported.next(), supported.next()) {
            (None, _) => return Ok(left),
            (Some((q, right)), None) => return BinaryMixture::new(p, q)?.enclose(left, right),
            _ => {}
        }
        self.mix(branches, std::convert::identity)
    }

    fn mix<T, I>(&mut self, branches: I, component: impl Fn(T) -> Interval + Copy) -> Result<Interval>
    where
        I: Iterator<Item = (Interval, T)> + Clone,
    {
        mixture_component_iter(branches, component, &mut self.endpoints, &mut self.suffix_mass)
    }
}

#[derive(Clone, Copy)]
struct BinaryMixture {
    left_upper: f64,
    right_upper: f64,
}

impl BinaryMixture {
    fn new(left: Interval, right: Interval) -> Result<Self> {
        let one = Interval::point(1.0);
        Ok(Self {
            left_upper: left.upper.min(one.sub(Interval::point(right.lower))?.upper),
            right_upper: right.upper.min(one.sub(Interval::point(left.lower))?.upper),
        })
    }

    fn enclose(self, left: Interval, right: Interval) -> Result<Interval> {
        // The minimum puts the largest feasible mass on the cheaper
        // endpoint. Negating the upper endpoints gives the maximum.
        let minimum = |a: f64, b: f64| -> Result<f64> {
            let (low, high, mass) = if a <= b {
                (a, b, self.left_upper)
            } else {
                (b, a, self.right_upper)
            };
            let low = Interval::point(low);
            let high = Interval::point(high);
            Ok(high.sub(high.sub(low)?.scale(mass)?)?.lower.max(low.lower))
        };
        Interval::new(minimum(left.lower, right.lower)?, -minimum(-left.upper, -right.upper)?)
    }
}

pub(super) fn validate_mixture_mass_iter<T, I>(branches: I) -> Result<()>
where
    I: Iterator<Item = (Interval, T)> + Clone,
{
    let mut lower_mass = Interval::point(0.0);
    let mut upper_mass = Interval::point(0.0);
    for (probability, _) in branches.clone() {
        probability.validate()?;
        if probability.lower < 0.0 || probability.upper > 1.0 {
            return Err("invalid conditional branch probability".into());
        }
        lower_mass = lower_mass.add(Interval::point(probability.lower))?;
        upper_mass = upper_mass.add(Interval::point(probability.upper))?;
    }
    use std::cmp::Ordering::{Greater, Less};
    if lower_mass.lower > 1.0 || upper_mass.upper < 1.0
        || (lower_mass.upper > 1.0
            && exact_mass_cmp_one(branches.clone().map(|(p, _)| p.lower)) == Greater)
        || (upper_mass.lower < 1.0
            && exact_mass_cmp_one(branches.map(|(p, _)| p.upper)) == Less)
    {
        return Err("conditional branch probabilities cannot sum to one".into());
    }
    Ok(())
}

/// Compare a sum of validated binary64 probabilities to one exactly.
fn exact_mass_cmp_one(probabilities: impl Iterator<Item = f64>) -> std::cmp::Ordering {
    use std::cmp::Ordering::Greater;
    // Units of 2^-1074 make every probability integral. One occupies bit
    // 1074, and the first sum above one fits before the next 64-bit limb.
    const ONE_TOP: u64 = 1 << (1074 - 16 * 64);
    let mut mass = [0u64; 17];
    for probability in probabilities.filter(|&p| p != 0.0) {
        let bits = probability.to_bits();
        let exponent = ((bits >> 52) & 0x7ff) as usize;
        let fraction = bits & ((1 << 52) - 1);
        let significand = if exponent == 0 { fraction } else { fraction | (1 << 52) };
        let shift = exponent.saturating_sub(1);
        let index = shift / 64;
        let shifted = u128::from(significand) << (shift % 64);
        let sum = u128::from(mass[index]) + shifted;
        mass[index] = sum as u64;
        let mut carry = (sum >> 64) as u64;
        for limb in &mut mass[index + 1..] {
            if carry == 0 {
                break;
            }
            let (next, overflow) = limb.overflowing_add(carry);
            *limb = next;
            carry = u64::from(overflow);
        }
        if mass[16] > ONE_TOP {
            return Greater;
        }
    }
    mass[16].cmp(&ONE_TOP).then_with(|| mass[..16].iter().any(|&limb| limb != 0).cmp(&false))
}

fn mixture_component_iter<T, I>(
    branches: I,
    component: impl Fn(T) -> Interval + Copy,
    endpoints: &mut Vec<(Interval, f64)>,
    suffix_mass: &mut Vec<f64>,
) -> Result<Interval>
where
    I: Iterator<Item = (Interval, T)> + Clone,
{
    let supported = || branches.clone().filter(|(probability, _)| probability.upper > 0.0);
    let support = supported().map(|(_, value)| component(value)).reduce(Interval::hull)
        .ok_or("conditional mixture has no supported outcome")?;
    if support.lower == support.upper {
        return Ok(support);
    }
    endpoints.clear();
    endpoints.extend(supported().map(|(p, value)| (p, component(value).lower)));
    suffix_mass.resize(endpoints.len(), 0.0);
    let lower = minimum_mixture(endpoints, suffix_mass)?;
    endpoints.clear();
    endpoints.extend(supported().map(|(p, value)| (p, -component(value).upper)));
    suffix_mass.resize(endpoints.len(), 0.0);
    let upper = -minimum_mixture(endpoints, suffix_mass)?;
    Interval::new(lower.max(support.lower), upper.min(support.upper))
}

/// For sorted endpoints, the minimum allocates as much mass as feasible
/// to every prefix. Summation by parts expresses the expectation via those
/// prefix masses, so each rounding error can be directed outwards.
fn minimum_mixture(
    endpoints: &mut [(Interval, f64)],
    suffix_mass: &mut [f64],
) -> Result<f64> {
    endpoints.sort_unstable_by(|a, b| a.1.total_cmp(&b.1));
    minimum_mixture_sorted(endpoints, suffix_mass)
}

fn minimum_mixture_sorted(endpoints: &[(Interval, f64)], suffix_mass: &mut [f64]) -> Result<f64> {
    // The same outward-rounded interval operations as Interval, including
    // their exact zero and unit shortcuts, on endpoints that are already
    // validated. A non-finite intermediate leaves a non-finite result.
    let zero = RawInterval(0.0, 0.0);
    let mut mandatory = zero;
    for ((probability, _), suffix) in endpoints.iter().zip(suffix_mass.iter_mut()).rev() {
        *suffix = mandatory.0;
        mandatory = mandatory.add(RawInterval::point(probability.lower));
    }
    let mut capacity = zero;
    let last = endpoints.last().ok_or("empty mixture")?.1;
    let mut minimum = RawInterval::point(last);
    for (index, adjacent) in endpoints.windows(2).enumerate() {
        let [(probability, left), (_, right)] = adjacent else {
            return Err("invalid mixture endpoint window".into());
        };
        capacity = capacity.add(RawInterval::point(probability.upper));
        let available = RawInterval::point(1.0).sub(RawInterval::point(suffix_mass[index]));
        let mass = capacity.1.min(available.1).clamp(0.0, 1.0);
        if !capacity.1.is_finite() || !available.1.is_finite() {
            return Err("invalid cell interval".into());
        }
        let gap = RawInterval::point(*right).sub(RawInterval::point(*left));
        minimum = minimum.sub(gap.mul(RawInterval::point(mass)));
    }
    if !(minimum.0.is_finite() && minimum.1.is_finite() && mandatory.0.is_finite() && mandatory.1.is_finite()) {
        return Err("invalid cell interval".into());
    }
    Ok(minimum.0)
}

/// Interval arithmetic without per-operation validation, for the mixture
/// inner loop. Each operation matches the corresponding Interval method.
#[derive(Clone, Copy, PartialEq)]
struct RawInterval(f64, f64);

impl RawInterval {
    #[inline]
    fn point(value: f64) -> Self {
        Self(value, value)
    }
    #[inline]
    fn is_zero(self) -> bool {
        self.0 == 0.0 && self.1 == 0.0
    }
    #[inline]
    fn add(self, other: Self) -> Self {
        if self.is_zero() {
            return other;
        }
        if other.is_zero() {
            return self;
        }
        Self((self.0 + other.0).next_down(), (self.1 + other.1).next_up())
    }
    #[inline]
    fn sub(self, other: Self) -> Self {
        if self.0 == self.1 && self == other {
            return Self(0.0, 0.0);
        }
        self.add(Self(-other.1, -other.0))
    }
    #[inline]
    fn mul(self, other: Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self(0.0, 0.0);
        }
        if self == Self(1.0, 1.0) {
            return other;
        }
        if other == Self(1.0, 1.0) {
            return self;
        }
        let products = [self.0 * other.0, self.0 * other.1, self.1 * other.0, self.1 * other.1];
        Self(
            products.iter().copied().fold(f64::INFINITY, f64::min).next_down(),
            products.iter().copied().fold(f64::NEG_INFINITY, f64::max).next_up(),
        )
    }
}

/// Risk and resource shadow prices used by the operating constraint contract.
/// Net profit is always scored at unit weight.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OperatingConstraints {
    /// Settlement currency per currency squared (inverse currency).
    pub running_risk: f64,
    /// Settlement currency per request, then inverse seconds for capital time.
    pub resources: Vec<f64>,
}
impl OperatingConstraints {
    pub fn validate(&self) -> Result<()> {
        if self.resources.len() != RESOURCE_DIMENSIONS.len()
            || [self.running_risk]
                .iter()
                .chain(&self.resources)
                .any(|&weight| !weight.is_finite() || weight < 0.0)
        {
            return Err("invalid operating constraints".into());
        }
        Ok(())
    }
    /// The profit-first value `Π − μR − ν·c`.
    pub fn score(&self, value: &ValueVector) -> Result<Interval> {
        self.validate()?;
        value.validate()?;
        let mut score = value
            .profit
            .sub(value.running_risk.scale(self.running_risk)?)?;
        score = score.sub(value.resources[REQUESTS].scale(self.resources[REQUESTS])?)?;
        score = score.sub(value.resources[CAPITAL_SECONDS].scale(self.resources[CAPITAL_SECONDS])?)?;
        Ok(score)
    }
}
