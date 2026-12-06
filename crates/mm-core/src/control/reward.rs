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
/// `capital_money_seconds`: position margin and working opening-order
/// margin, integrated over the modeled inventory and order path.
pub const RESOURCE_DIMENSIONS: &[&str] = &["venue_requests", "capital_money_seconds"];
pub const RESOURCE_COUNT: usize = 2;
pub const REQUESTS: usize = 0;
pub const CAPITAL_SECONDS: usize = 1;
pub type ResourceVector = [Interval; RESOURCE_COUNT];

/// Shared predictable path-risk moments for a conditional fill law.
/// The six moments are accumulated once by a joint kernel and reused for
/// every initial inventory q0.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PathRiskMoments {
    pub b0: f64,
    pub b_bid: f64,
    pub b_ask: f64,
    pub b_bid_bid: f64,
    pub b_ask_ask: f64,
    pub b_bid_ask: f64,
}

impl PathRiskMoments {
    pub const ZERO: Self = Self {
        b0: 0.0, b_bid: 0.0, b_ask: 0.0,
        b_bid_bid: 0.0, b_ask_ask: 0.0, b_bid_ask: 0.0,
    };

    /// Add one predictable Mark quadratic-variation increment. Fill counts
    /// are the left limits before the Mark move.
    pub fn add(&mut self, fills_bid: f64, fills_ask: f64, mark_variation_ticks: f64) -> Result<()> {
        if ![fills_bid, fills_ask, mark_variation_ticks].iter().all(|x| x.is_finite())
            || fills_bid < 0.0 || fills_ask < 0.0 || mark_variation_ticks < 0.0
        {
            return Err("invalid path-risk moment increment".into());
        }
        self.b0 += mark_variation_ticks;
        self.b_bid += fills_bid * mark_variation_ticks;
        self.b_ask += fills_ask * mark_variation_ticks;
        self.b_bid_bid += fills_bid * fills_bid * mark_variation_ticks;
        self.b_ask_ask += fills_ask * fills_ask * mark_variation_ticks;
        self.b_bid_ask += fills_bid * fills_ask * mark_variation_ticks;
        self.validate()
    }

    /// Expected running risk divided by u² for initial inventory q0.
    pub fn normalized_risk(&self, q0: f64) -> Result<f64> {
        if !q0.is_finite() {
            return Err("invalid initial inventory for path risk".into());
        }
        self.validate()?;
        let initial = q0 * q0 * self.b0;
        let cross = 2.0 * q0 * (self.b_bid - self.b_ask);
        let filled = self.b_bid_bid + self.b_ask_ask - 2.0 * self.b_bid_ask;
        let value = initial + cross + filled;
        if !value.is_finite() {
            return Err("path-risk moments overflow".into());
        }
        let roundoff = (initial.abs() + cross.abs() + filled.abs())
            * (8.0 * f64::EPSILON);
        if value < -roundoff {
            return Err("joint path-risk moments imply negative inventory risk".into());
        }
        Ok(value.max(0.0))
    }

    pub fn validate(&self) -> Result<()> {
        if [self.b0, self.b_bid, self.b_ask, self.b_bid_bid, self.b_ask_ask, self.b_bid_ask]
            .iter().any(|x| !x.is_finite() || *x < 0.0)
        {
            return Err("invalid path-risk moments".into());
        }
        Ok(())
    }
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

/// Frozen account fee schedule. An identified private execution has one
/// rounding operation. Public service totals do not identify that partition.
fn zero_fee_residual() -> Interval {
    Interval::point(0.0)
}

fn is_zero_fee_residual(rate: &Interval) -> bool {
    *rate == Interval::point(0.0)
}

/// Version and arithmetic identity of the official fee schedule frozen by a
/// forecast. Empirical fee residuals are applicable only to this schedule
/// version and contract unit mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MakerFeeScheduleIdentity {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u64>,
    pub rate_millibp: i64,
    pub notional_multiplier: i128,
    pub tick_atoms: i64,
    pub lot_atoms: i64,
    pub finer: i128,
    pub coarser: i128,
    pub units_per_money: i128,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct MakerFee {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    schedule_version: Option<u64>,
    rate_millibp: i64,
    notional_multiplier: i128,
    tick_atoms: i64,
    lot_atoms: i64,
    /// Fee units (10^−rounding_scale money) per money atom, as a ratio.
    finer: i128,
    coarser: i128,
    /// Number of fee units in one settlement currency unit.
    units_per_money: i128,
    /// Empirical booked-fee correction relative to the frozen official fee
    /// schedule, applied per unit of notional money.
    /// Omit the zero default so legacy decision records reserialize byte for
    /// byte while nonzero forecasts retain the calibration they froze.
    #[serde(default = "zero_fee_residual", skip_serializing_if = "is_zero_fee_residual")]
    fee_residual_rate: Interval,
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
            schedule_version: Some(fees.version),
            rate_millibp: fees.maker_fee_millibp,
            notional_multiplier: contract.notional(1, 1)?,
            tick_atoms: units.tick,
            lot_atoms: units.lot,
            finer, coarser,
            units_per_money: 10_i128.checked_pow(u32::from(scale)).ok_or("fee scale overflow")?,
            fee_residual_rate: zero_fee_residual(),
        })
    }

    /// Attach the released private calibration to the current official
    /// schedule. The empirical interval is a valuation input, not a fee
    /// authorization or an exchange-side fee change.
    pub fn with_fee_residual_rate(mut self, rate: Interval) -> Result<Self> {
        rate.validate()?;
        self.fee_residual_rate = rate;
        Ok(self)
    }

    pub fn schedule_identity(self) -> MakerFeeScheduleIdentity {
        MakerFeeScheduleIdentity {
            version: self.schedule_version,
            rate_millibp: self.rate_millibp,
            notional_multiplier: self.notional_multiplier,
            tick_atoms: self.tick_atoms,
            lot_atoms: self.lot_atoms,
            finer: self.finer,
            coarser: self.coarser,
            units_per_money: self.units_per_money,
        }
    }

    /// Apply history only when it was measured against the official
    /// schedule frozen here. Unkeyed legacy averages remain reportable but
    /// are not transferred across fee schedules.
    pub fn with_fee_residual_law(self, law: &super::model::FeeResidualLaw) -> Result<Self> {
        law.validate()?;
        if law.observations == 0
            || (self.schedule_version.is_some() && law.schedule == Some(self.schedule_identity())) {
            self.with_fee_residual_rate(law.observed_mean_rate)
        } else {
            Ok(self)
        }
    }

    /// The current official schedule's fee for an identified trade in
    /// settlement money, without the private empirical correction.
    pub fn official_execution(&self, price_atoms: i64, quantity_atoms: i64) -> Option<Interval> {
        if price_atoms <= 0 || quantity_atoms < 0 { return None; }
        let numerator = i128::from(price_atoms).checked_mul(i128::from(quantity_atoms))?
            .checked_mul(self.notional_multiplier)?.checked_mul(i128::from(self.rate_millibp))?
            .checked_mul(self.finer)?;
        let denominator = crate::contracts::FEE_RATE_DENOMINATOR.checked_mul(self.coarser)?;
        if denominator <= 0 || self.units_per_money <= 0 { return None; }
        let lower = numerator.div_euclid(denominator);
        let upper = lower.checked_add(i128::from(numerator.rem_euclid(denominator) != 0))?;
        // Divide by the integer power of ten: narrowing a decimal unit to
        // binary64 before multiplying could shift both endpoints inward.
        Interval::from_integer(lower).hull(Interval::from_integer(upper))
            .div_positive(Interval::from_integer(self.units_per_money)).ok()
    }

    /// Valuation of one identified execution in settlement money. The
    /// official interval encloses schedule rounding. The added historical
    /// mean is a conditional expectation input per unit of notional.
    pub fn execution(&self, price_atoms: i64, quantity_atoms: i64) -> Option<Interval> {
        let official = self.official_execution(price_atoms, quantity_atoms)?;
        let notional_atoms = i128::from(price_atoms)
            .checked_mul(i128::from(quantity_atoms))?
            .checked_mul(self.notional_multiplier)?;
        let money_units = if self.finer > 1 {
            self.units_per_money.checked_div(self.finer)?
        } else {
            self.units_per_money.checked_mul(self.coarser)?
        };
        if money_units <= 0 {
            return None;
        }
        let notional = Interval::from_integer(notional_atoms)
            .div_positive(Interval::from_integer(money_units)).ok()?;
        official.add(notional.mul(self.fee_residual_rate).ok()?).ok()
    }

    /// Per-lot valuation with an envelope for official fee rounding under
    /// every execution partition, plus the same historical mean correction.
    /// floor(mx) >= m floor(x) and ceil(mx) <= m ceil(x) for integer m.
    pub fn split_lot(&self, price_ticks: i64) -> Option<Interval> {
        self.execution(price_ticks.checked_mul(self.tick_atoms)?, 1)?
            .mul(Interval::from_integer(i128::from(self.lot_atoms))).ok()
    }
}

/// Execution cash above the marked value of the new inventory.
pub(super) fn execution_cash(mark_less_execution: Interval, side: i8, fee: Interval) -> Result<Interval> {
    if !matches!(side, -1 | 1) {
        return Err("invalid execution side".into());
    }
    mark_less_execution.scale(f64::from(side))?.sub(fee)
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
    /// the signed total fee of this execution.
    pub fn fill(&mut self, side: i8, lots: i64, price_ticks: i64, execution_fee: f64) {
        let signed = f64::from(side) * lots as f64;
        let price = price_ticks as f64;
        self.profit += self.money_per_lot_tick * signed * (self.coordinate_ticks - price) - execution_fee;
        self.maker_notional += self.money_per_lot_tick * lots as f64 * price;
        self.position_lots += signed;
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

#[derive(Default)]
pub(super) struct MixtureScratch {
    endpoints: Vec<(Interval, f64)>,
    suffix_mass: Vec<f64>,
}

impl MixtureScratch {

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
/// Net profit is always scored at unit weight. A venue-window opportunity
/// continuation prices its own request scarcity, so the request weight here
/// must represent a separately authorized rate constraint.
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
        value.validate()?;
        self.score_components(value.profit, value.running_risk, value.resources, |total, part, weight| {
            total.sub(part.scale(weight)?)
        })
    }

    pub(super) fn score_components<T>(
        &self,
        profit: T,
        risk: T,
        resources: [T; RESOURCE_COUNT],
        subtract_weighted: impl Fn(T, T, f64) -> Result<T>,
    ) -> Result<T> {
        self.validate()?;
        Self::apply_weights(profit, risk, resources, self.running_risk, &self.resources, subtract_weighted)
    }

    fn apply_weights<T>(
        profit: T,
        risk: T,
        resources: [T; RESOURCE_COUNT],
        risk_weight: f64,
        resource_weights: &[f64],
        subtract_weighted: impl Fn(T, T, f64) -> Result<T>,
    ) -> Result<T> {
        let mut score = subtract_weighted(profit, risk, risk_weight)?;
        for (component, &weight) in resources.into_iter().zip(resource_weights) {
            score = subtract_weighted(score, component, weight)?;
        }
        Ok(score)
    }

    /// Reference rows whose holding payoff already includes path risk.
    pub(super) fn score_cash_and_resources(
        profit: f64,
        resources: [f64; RESOURCE_COUNT],
        weights: [f64; RESOURCE_COUNT],
    ) -> Result<f64> {
        if weights.iter().any(|weight| !weight.is_finite() || *weight < 0.0) {
            return Err("invalid resource weights".into());
        }
        let score = Self::apply_weights(profit, 0.0, resources, 0.0, &weights, |total, part, weight| {
            Ok(total - part * weight)
        })?;
        score.is_finite().then_some(score).ok_or("non-finite economic score".into())
    }

    pub(super) fn score_point(
        &self,
        profit: f64,
        risk: f64,
        resources: [f64; RESOURCE_COUNT],
    ) -> Result<f64> {
        let score = self.score_components(profit, risk, resources, |total, part, weight| {
            Ok(total - part * weight)
        })?;
        score.is_finite().then_some(score).ok_or("non-finite economic score".into())
    }
}
