//! The one reward of a random step (final design §8, K4):
//!
//!   r = D − μR − ν·c,
//!   D = u q (M_H − M_t) + u Σ_j s_j f_j (M_H − p_j) − Fee + Funding,
//!   R = Σ_j (u q_(j−))² (ΔM_j)²,
//!
//! with c the venue requests and the capital money·seconds the step really
//! occupies. `ValueVector` carries (Maker notional, D, R, c) of one step;
//! `OperatingConstraints::score` is the only place they are weighted.
//!
//! Coordinates. Accounts, risk R and Funding are in Official Mark M. The
//! point path values D in the prediction coordinate M̃ = M + α of K1/K4:
//! with the potential Φ(s) = u q α(s) the step earns D′ = D + Φ(s′) − Φ(s),
//! which is what `StepReward` accumulates when its coordinate is M̃:
//!
//!   hold q over a segment:   u q (M̃′ − M̃)            [= u q ΔM + q u Δα]
//!   fill s·f at p at M̃′:     u s f (M̃′ − p) − fee     [= u s f (M′ − p) − fee + u s f α′]
//!
//! so Σ D′ = Σ D + Φ(s_T) − Φ(s_0) along any path (the q u Δα of the holds
//! and the u s f α′ of the fills telescope to u q_T α_T − u q_0 α_0). Values
//! in that coordinate are V′ = V − Φ; the terminal value subtracts Φ(s_T)
//! (`terminal::TerminalExitRow::arriving_potential_money`), which returns
//! the accumulated wealth to Official Mark accounting. Φ(s_0) is common to
//! every action of a cut.
//!
//! Order of events. A step is accumulated in the order its events happen:
//! each `hold` charges the risk of the position carried before the next
//! event, each `fill` changes the position for the holds that follow. A
//! fill followed by a Mark move pays risk on the new position; the same
//! move before the fill does not (design §17 path risk).
use super::interval::Interval;
use crate::Result;
use serde::{Deserialize, Serialize};

/// Resource dimensions of `ValueVector::resources`, in order.
///
/// `venue_requests`: order requests the valued policy sends to the venue
/// (Post, Amend, Cancel and the disposal's reductions), one per request at
/// the time it is sent. The authorization bounds the rate of these economic
/// commands; the Learner measures the same count (`OperatingWindows`).
///
/// `capital_money_seconds`: margin money held times seconds. The margin is
/// the contract's required margin at the Mark of the gross quantity the
/// account can be made to hold: |position| plus the remaining quantity of
/// every own order that rests or is in flight (`State::occupied_margin_at`
/// for the measurement; the same gross quantity for a valued action).
pub const RESOURCE_DIMENSIONS: &[&str] = &["venue_requests", "capital_money_seconds"];
pub const RESOURCE_COUNT: usize = 2;
pub const REQUESTS: usize = 0;
pub const CAPITAL_SECONDS: usize = 1;
pub type ResourceVector = [Interval; RESOURCE_COUNT];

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

/// The signed Maker fee of own fills (design K4, §16.1): the account's real
/// rate (negative: a rebate) on the fill's notional, rounded at the venue's
/// fee precision for the smallest quantity that can execute on its own (one
/// lot) and accumulated over the lots: a charge rounds up, a rebate's
/// magnitude down. Exact integers; linear in the lots filled at one price,
/// so one per-lot fee serves every quantity of a price row.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MakerFee {
    rate_millibp: i64,
    /// Money atoms of one lot per price tick.
    lot_tick_notional: i128,
    /// Fee units (10^−rounding_scale money) per money atom, as a ratio.
    finer: i128,
    coarser: i128,
    /// Money of one fee unit.
    unit_money: f64,
}

impl MakerFee {
    /// The fee law of the account's schedule usable at `now_ns`.
    pub fn new(contract: &crate::contracts::Contract, now_ns: u64) -> Result<Self> {
        let fees = contract.fee_schedule.as_ref()
            .filter(|fees| fees.usable_at(now_ns / 1_000_000))
            .ok_or("no eligible official fee schedule")?;
        let units = contract.units();
        let scale = fees.rounding_scale;
        let finer = 10_i128.checked_pow(u32::from(scale.saturating_sub(contract.money_decimals)))
            .ok_or("fee scale overflow")?;
        let coarser = 10_i128.checked_pow(u32::from(contract.money_decimals.saturating_sub(scale)))
            .ok_or("fee scale overflow")?;
        Ok(Self {
            rate_millibp: fees.maker_fee_millibp,
            lot_tick_notional: contract.notional(units.tick, units.lot)?,
            finer, coarser,
            unit_money: 10_f64.powi(-i32::from(scale)),
        })
    }

    /// Signed fee, money, of one lot executed at `price_ticks`. None when
    /// the exact product leaves the integer range.
    pub fn per_lot(&self, price_ticks: i64) -> Option<f64> {
        if price_ticks <= 0 {
            return None;
        }
        let magnitude = i128::from(self.rate_millibp).abs();
        let notional = self.lot_tick_notional.checked_mul(i128::from(price_ticks))?;
        let numerator = notional.checked_mul(magnitude)?.checked_mul(self.finer)?;
        let denominator = crate::contracts::FEE_RATE_DENOMINATOR.checked_mul(self.coarser)?;
        let charge = self.rate_millibp > 0;
        let units = numerator / denominator + i128::from(charge && numerator % denominator != 0);
        let money = units as f64 * self.unit_money;
        Some(if charge { money } else { -money })
    }
}

/// Point Funding cash of one settlement per lot held long, money (design
/// K4, K6): −rate × M, the settlement's point rate
/// (`snapshot::HorizonFundingSettlement::point_rate`, the Learner's
/// conditional mean of the settled rate) times the Official Mark money per
/// lot at the valuation cut, the predictor of the settlement Mark (no
/// Official Mark drift is added). The settlement's `rate` interval is its
/// support only, never a source of this point. None when either input is
/// not a finite point of its domain.
pub fn funding_cash_point(point_rate: f64, mark_money_per_lot: f64) -> Option<f64> {
    (point_rate.is_finite() && mark_money_per_lot.is_finite() && mark_money_per_lot > 0.0)
        .then(|| -point_rate * mark_money_per_lot)
}

/// One step's point reward accumulated in the order of its events (design
/// K4; module documentation). Prices are in ticks of the coordinate the
/// caller values the step in, positions in signed lots.
#[derive(Debug, Clone, Copy)]
pub struct StepReward {
    money_per_lot_tick: f64,
    position_lots: f64,
    coordinate_ticks: f64,
    profit: f64,
    risk: f64,
    maker_notional: f64,
    requests: f64,
    capital_seconds: f64,
}

impl StepReward {
    /// A step that starts with `origin_lots` at coordinate price
    /// `coordinate_ticks` and sends `requests` venue requests at its cut.
    pub fn at(origin_lots: i64, coordinate_ticks: f64, money_per_lot_tick: f64, requests: f64) -> Self {
        Self {
            money_per_lot_tick, position_lots: origin_lots as f64, coordinate_ticks,
            profit: 0.0, risk: 0.0, maker_notional: 0.0, requests, capital_seconds: 0.0,
        }
    }

    /// The position carried over one segment of the step, before its next
    /// event: the coordinate moves by `change_ticks`, the Official Mark
    /// accumulates `mark_variance_ticks` (ticks²: Σ (ΔM)² of the segment in
    /// expectation) and `capital_money` of margin is held for `seconds`.
    pub fn hold(&mut self, change_ticks: f64, mark_variance_ticks: f64, capital_money: f64, seconds: f64) {
        let exposure = self.money_per_lot_tick * self.position_lots;
        self.profit += exposure * change_ticks;
        self.risk += exposure * exposure * mark_variance_ticks;
        self.capital_seconds += capital_money * seconds;
        self.coordinate_ticks += change_ticks;
    }

    /// An own Maker fill of `lots` on `side` (+1 bought, −1 sold) at
    /// `price_ticks`, at the coordinate the holds before it reached, paying
    /// the signed `fee_per_lot` (`MakerFee::per_lot`).
    pub fn fill(&mut self, side: i8, lots: i64, price_ticks: i64, fee_per_lot: f64) {
        let signed = f64::from(side) * lots as f64;
        let price = price_ticks as f64;
        self.profit += self.money_per_lot_tick * signed * (self.coordinate_ticks - price) - lots as f64 * fee_per_lot;
        self.maker_notional += self.money_per_lot_tick * lots as f64 * price;
        self.position_lots += signed;
    }

    /// A Funding settlement inside the step: the position held at the
    /// settlement cut receives `cash_per_lot` (signed money per lot long),
    /// once. External flows are not rewards and have no entry here.
    pub fn settle_funding(&mut self, cash_per_lot: f64) {
        self.profit += self.position_lots * cash_per_lot;
    }

    pub fn finish(self) -> ValueVector {
        ValueVector {
            maker_notional: Interval::point(self.maker_notional),
            profit: Interval::point(self.profit),
            running_risk: Interval::point(self.risk),
            resources: [Interval::point(self.requests), Interval::point(self.capital_seconds)],
        }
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
}

impl MixtureScratch {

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

/// How far a sum of `count` branch probabilities, each a computed binary64
/// point, can stand from one by rounding alone: one unit in the last place
/// of one per term (each term carries at most half of it, its sum at most
/// another half). The one rule for every check that a point law's branches
/// sum to one (this module's mixtures, the terminal point disposal).
pub fn branch_mass_tolerance(count: usize) -> f64 {
    f64::EPSILON * count as f64
}

pub(super) fn validate_mixture_mass_iter<T, I>(branches: I) -> Result<()>
where
    I: Iterator<Item = (Interval, T)> + Clone,
{
    let mut lower_mass = Interval::point(0.0);
    let mut upper_mass = Interval::point(0.0);
    let mut count = 0usize;
    for (probability, _) in branches.clone() {
        count += 1;
        probability.validate()?;
        if probability.lower < 0.0 || probability.upper > 1.0 {
            return Err("invalid conditional branch probability".into());
        }
        lower_mass = lower_mass.add(Interval::point(probability.lower))?;
        upper_mass = upper_mass.add(Interval::point(probability.upper))?;
    }
    use std::cmp::Ordering::{Greater, Less};
    // Exactly, then within the rounding of the terms themselves.
    let tolerance = branch_mass_tolerance(count);
    let above = lower_mass.lower > 1.0 || (lower_mass.upper > 1.0
        && exact_mass_cmp_one(branches.clone().map(|(p, _)| p.lower)) == Greater);
    let below = upper_mass.upper < 1.0 || (upper_mass.lower < 1.0
        && exact_mass_cmp_one(branches.map(|(p, _)| p.upper)) == Less);
    if (above && lower_mass.lower - 1.0 > tolerance) || (below && 1.0 - upper_mass.upper > tolerance) {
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
    /// r = D − μR − ν·c (design K4): the only weighting of a step's
    /// components. A resource a continuation value already charged is not
    /// charged again by the caller.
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
