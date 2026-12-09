//! The one reward of a random step (final design §8, K4):
//!
//!   r = D − μR − ν·c,
//!   D = u q (X_H − X_t) + u Σ_j s_j f_j (X_H − p_j) − Fee + Funding,
//!   R = Σ_j (u q_(j−))² (ΔX_j)²,
//!
//! with c the venue requests and the capital money·seconds the step really
//! occupies. `ValueVector` carries (D, R, c) of one step;
//! `OperatingConstraints::score` is the only place they are weighted.
//!
//! Order of events. A step is accumulated in the order its events happen:
//! each BBO price move charges risk on the inventory immediately before
//! that move. A fill changes the inventory used by all later moves.
use super::interval::Interval;
use crate::{
    RESIDUAL_DECIMALS, Result,
    contracts::Contract,
    facts::{MARK_EXACT_SCALE, OfficialMark, settled_funding_rate},
};
use serde::{Deserialize, Serialize};

/// Resource dimensions of `ValueVector::resources`, in order.
///
/// `venue_requests`: one priced request per Post, Amend or Cancel sent.
/// Protective reductions consume the separate hard safety budget. The
/// Learner records those attempts alongside the priced request count.
///
/// `capital_money_seconds`: position margin, working opening-order margin,
/// and the remaining positive fee liability reserved for those orders,
/// integrated over the modeled inventory and order path.
pub const RESOURCE_DIMENSIONS: &[&str] = &["venue_requests", "capital_money_seconds"];
pub const RESOURCE_COUNT: usize = 2;
pub const REQUESTS: usize = 0;
pub const CAPITAL_SECONDS: usize = 1;
pub type ResourceVector = [Interval; RESOURCE_COUNT];

/// Economic price X in twice native price atoms, so a half tick is exact.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct EconomicPrice(i128);

impl EconomicPrice {
    pub fn from_bbo_atoms(bid: i64, ask: i64) -> Result<Self> {
        if bid <= 0 || ask <= bid {
            return Err("invalid BBO for the economic price".into());
        }
        Ok(Self(i128::from(bid) + i128::from(ask)))
    }

    fn from_execution_atoms(atoms: i64) -> Result<Self> {
        if atoms <= 0 {
            return Err("invalid execution price".into());
        }
        Ok(Self(2 * i128::from(atoms)))
    }

    /// The mid in price atoms (half-atom resolution).
    pub(crate) fn half_atoms(self) -> f64 {
        self.0 as f64 / 2.0
    }

    /// Value the signed inventory in settlement currency at this exact BBO.
    pub fn inventory_value(self, contract: &Contract, position_atoms: i64) -> Result<Interval> {
        position_value(contract, position_atoms, self.0, 2)
    }
}

const MARK_ATOM_SCALE: i128 = 10_i128.pow(MARK_EXACT_SCALE as u32);

/// A positive Official Mark in exact venue price atoms at MARK_EXACT_SCALE.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AccountingMark(i128);

impl AccountingMark {
    pub(crate) fn from_exact_atoms(atoms: i128) -> Result<Self> {
        if atoms <= 0 {
            return Err("invalid Official Mark".into());
        }
        Ok(Self(atoms))
    }

    pub(crate) fn from_observation(mark: &OfficialMark) -> Result<Self> {
        Self::from_exact_atoms(mark.exact_atoms()?)
    }

    pub(crate) fn margin_atoms(self) -> Result<i64> {
        let rounded = self.0 / MARK_ATOM_SCALE + i128::from(self.0 % MARK_ATOM_SCALE != 0);
        i64::try_from(rounded)
            .map_err(|_| "Official Mark margin price exceeds native precision".into())
    }

    pub(crate) fn inventory_value(self, contract: &Contract, position_atoms: i64) -> Result<Interval> {
        position_value(contract, position_atoms, self.0, MARK_ATOM_SCALE)
    }

    /// Funding uses the signed position and the Official Mark at settlement.
    pub(crate) fn funding_cash(
        self, contract: &Contract, position_atoms: i64, rate: Interval,
    ) -> Result<Interval> {
        self.inventory_value(contract, position_atoms)?.mul(rate)?.scale(-1.0)
    }

    pub(crate) fn settled_funding_cash(
        self, contract: &Contract, position_atoms: i64, rate_atoms: i128,
    ) -> Result<Interval> {
        self.funding_cash(contract, position_atoms, settled_funding_rate(rate_atoms)?)
    }
}

/// The common X/M position basis at one cut. Flat inventory has zero basis
/// even if neither price is available.
pub(crate) fn inventory_basis(
    contract: &Contract, position_atoms: i64, x: Option<EconomicPrice>, mark: Option<AccountingMark>,
) -> Result<Interval> {
    if position_atoms == 0 {
        return Ok(Interval::point(0.0));
    }
    let x = x.ok_or("Unknown: inventory basis lacks the economic BBO")?;
    let mark = mark.ok_or("Unknown: inventory basis lacks the Official Mark")?;
    let difference = x.0.checked_mul(MARK_ATOM_SCALE / 2)
        .and_then(|atoms| atoms.checked_sub(mark.0))
        .ok_or("economic to Official Mark basis overflow")?;
    position_value(contract, position_atoms, difference, MARK_ATOM_SCALE)
}

/// Exact integer factors, enclosed in settlement currency after conversion.
fn position_value(
    contract: &Contract, position_atoms: i64, price: i128, atoms_per_price: i128,
) -> Result<Interval> {
    if position_atoms == 0 || price == 0 {
        return Ok(Interval::point(0.0));
    }
    let money_scale = 10_i128.checked_pow(u32::from(contract.money_decimals))
        .ok_or("settlement money scale overflow")?;
    let multiplier = contract.notional_multiplier()?;
    let position = i128::from(position_atoms);
    let value = price.checked_mul(position).and_then(|product| product.checked_mul(multiplier));
    let numerator = match value {
        Some(value) => Interval::from_integer(value),
        None => Interval::from_integer(price)
            .mul(Interval::from_integer(position))?
            .mul(Interval::from_integer(multiplier))?,
    };
    let scale = atoms_per_price.checked_mul(money_scale).ok_or("settlement price scale overflow")?;
    numerator.div_positive(Interval::from_integer(scale))
}

/// Cash and risk due to an identified BBO jump on the inventory immediately
/// before the jump. Quantity includes the sign and is in venue atoms.
pub fn economic_quote_change(
    contract: &Contract, position_atoms: i64, from: Option<EconomicPrice>, to: Option<EconomicPrice>,
) -> Result<(Interval, Interval)> {
    if position_atoms == 0 {
        let zero = Interval::point(0.0);
        return Ok((zero, zero));
    }
    let from = from.ok_or("Unknown: exposed inventory lacks an opening economic BBO")?;
    let to = to.ok_or("Unknown: exposed inventory lacks a closing economic BBO")?;
    let cash = position_value(contract, position_atoms, to.0 - from.0, 2)?;
    Ok((cash, cash.square()?))
}

/// Exact booked cash or fees expressed in settlement units.
pub fn booked_money(amount: i128) -> Result<Interval> {
    Interval::from_integer(amount)
        .div_positive(Interval::from_integer(10_i128.pow(u32::from(RESIDUAL_DECIMALS))))
}

/// Capital-neutral wealth change with both inventory values measured in
/// the same price coordinate.
pub(crate) fn wealth_change(
    opening_inventory: Interval, closing_inventory: Interval, net_trading_cash: Interval,
) -> Result<Interval> {
    closing_inventory.sub(opening_inventory)?.add(net_trading_cash)
}

/// Intersect two calculations of the same change in X-denominated wealth.
pub(crate) fn reconcile_wealth_change(
    direct_x: Interval, marked_change: Interval, opening_basis: Interval, closing_basis: Interval,
) -> Result<Interval> {
    let converted = marked_change.add(closing_basis.sub(opening_basis)?)?;
    direct_x.clamp(converted.lower, converted.upper)
        .map_err(|_| "economic and Official Mark wealth changes disagree".into())
}

/// Economic margin integrated over a lease or its conditional holding-time
/// moment. Hard liability and available equity are handled by Core.
pub fn capital_money_seconds(
    contract: &Contract, margin_atoms: i128, seconds: Interval,
) -> Result<Interval> {
    seconds.validate()?;
    if margin_atoms < 0 || seconds.lower < 0.0 {
        return Err("negative economic margin or holding time".into());
    }
    let scale = 10_i128.checked_pow(u32::from(contract.money_decimals))
        .ok_or("capital money scale overflow")?;
    Ok(Interval::from_integer(margin_atoms).div_positive(Interval::from_integer(scale))?
        .mul(seconds)?.max(Interval::point(0.0)))
}

/// Occupied margin on a known venue state. Pending alternative generations
/// and the hard maximum liability are valued separately by Core.
pub(crate) fn economic_margin_atoms(
    contract: &Contract, position_atoms: i64, margin_mark_atoms: i64,
    working_orders: impl IntoIterator<Item = Result<(i8, i64, i64)>>,
) -> Result<i128> {
    let mut margin = contract.position_margin_at_mark(position_atoms, margin_mark_atoms)?;
    for order in working_orders {
        let (side, quantity_atoms, price_atoms) = order?;
        let reserve = contract.opening_order_margin(position_atoms, side, quantity_atoms, price_atoms)?;
        margin = margin.checked_add(reserve).ok_or("economic margin overflow")?;
    }
    Ok(margin)
}

/// Full resource reservation for an opening order generation at a known
/// account state. Margin and the maximum fee liability are separate native
/// account obligations, so both occupy capital while the order can still
/// execute.
pub(crate) fn economic_opening_order_reserve_atoms(
    contract: &Contract,
    position_atoms: i64,
    side: i8,
    quantity_atoms: i64,
    price_atoms: i64,
    at_ns: u64,
) -> Result<i128> {
    if quantity_atoms < 0 || !matches!(side, -1 | 1) {
        return Err("invalid opening-order resource reservation".into());
    }
    if quantity_atoms == 0 {
        return Ok(0);
    }
    let margin = contract.opening_order_margin(position_atoms, side, quantity_atoms, price_atoms)?;
    let fee = economic_opening_order_fee_reserve_atoms(contract, quantity_atoms, price_atoms, at_ns)?;
    margin
        .checked_add(fee)
        .ok_or_else(|| "opening-order margin and fee reserve overflow".into())
}

/// Conservative positive fee liability for the remaining quantity of one
/// working Maker generation. A rebate is not available capital until booked.
pub(crate) fn economic_opening_order_fee_reserve_atoms(
    contract: &Contract,
    quantity_atoms: i64,
    price_atoms: i64,
    at_ns: u64,
) -> Result<i128> {
    if quantity_atoms < 0 {
        return Err("negative outstanding opening-order fee quantity".into());
    }
    if quantity_atoms == 0 {
        return Ok(0);
    }
    contract.execution_fee_reserve(price_atoms, quantity_atoms, false, at_ns)
}


/// Self-financing reward of an execution at the contemporaneous BBO,
/// with the signed execution quantity and its fee in settlement currency.
pub(crate) fn economic_execution(
    contract: &Contract, quantity_atoms: i64, x: Option<EconomicPrice>, execution_atoms: i64, fee: Interval,
) -> Result<Interval> {
    let x = x.ok_or("Unknown: execution lacks its economic BBO")?;
    let execution = EconomicPrice::from_execution_atoms(execution_atoms)?;
    position_value(contract, quantity_atoms, x.0 - execution.0, 2)?.sub(fee)
}

/// Money value of `quantity_atoms` moved by `ticks` price ticks (a real
/// expected offset), enclosed outward: quantity × ticks × tick × multiplier
/// / money scale.
pub(crate) fn tick_offset_value(contract: &Contract, quantity_atoms: i64, ticks: f64) -> Result<Interval> {
    if !ticks.is_finite() {
        return Err("invalid tick offset".into());
    }
    let atoms = position_value(contract, quantity_atoms, i128::from(contract.units().tick), 1)?;
    atoms.mul(Interval::point(ticks))
}

/// Net cash of one execution in the same native units as economic_execution.
pub(crate) fn execution_cash(
    contract: &Contract, quantity_atoms: i64, execution_atoms: i64, fee: Interval,
) -> Result<Interval> {
    let execution = EconomicPrice::from_execution_atoms(execution_atoms)?;
    position_value(contract, quantity_atoms, -execution.0, 2)?.sub(fee)
}

/// Enclosures for economic profit (money), running risk (money²), and the resources
/// of [`RESOURCE_DIMENSIONS`] in their own units.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueVector {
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
            profit: zero,
            running_risk: zero,
            resources: [zero; RESOURCE_COUNT],
        }
    }
    pub fn validate(&self) -> Result<()> {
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
    /// Omit zero corrections in the journal encoding. Nonzero forecasts
    /// carry the calibration frozen at decision time.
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

    /// The official taker fee law of the same schedule (final design §5.2:
    /// the authorized disposal's protective reductions take liquidity).
    /// Private Maker fee calibration does not apply to taker executions.
    pub fn taker(contract: &crate::contracts::Contract, now_ns: u64) -> Result<Self> {
        let fees = contract.fee_schedule.as_ref()
            .filter(|fees| fees.usable_at(now_ns / 1_000_000))
            .ok_or("no eligible official fee schedule")?;
        if fees.taker_fee_millibp < 0 {
            return Err("terminal protective taker execution cannot receive a fee rebate".into());
        }
        let mut law = Self::new(contract, now_ns)?;
        law.rate_millibp = fees.taker_fee_millibp;
        Ok(law)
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

    /// Apply calibration measured under the official schedule frozen here.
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

#[derive(Default)]
pub(super) struct MixtureScratch {
    endpoints: Vec<(Interval, f64)>,
    suffix_mass: Vec<f64>,
}

impl MixtureScratch {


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
/// Net profit has unit weight. The request weight prices the authorized
/// operating constraint, while actual venue windows determine eligibility.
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
    /// Apply the authorized risk and resource prices once to net profit.
    pub fn score(&self, value: &ValueVector) -> Result<Interval> {
        self.validate()?;
        value.validate()?;
        let mut score = value.profit.sub(value.running_risk.scale(self.running_risk)?)?;
        for (component, &weight) in value.resources.into_iter().zip(&self.resources) {
            score = score.sub(component.scale(weight)?)?;
        }
        Ok(score)
    }
}

#[cfg(test)]
mod tests {
    //! Counterexamples of #410: the X/M potential, partitioned fees, risk on
    //! either inventory sign with a still Mark, and the one weighted reward.
    //! Test contract: tick = lot = 1 atom, money at 2 decimals, so a value of
    //! price atoms × quantity atoms is 1/100 USDC.
    use super::*;
    use crate::control::kernel::joint_fill::tests::test_contract;

    fn x(bid: i64, ask: i64) -> EconomicPrice {
        EconomicPrice::from_bbo_atoms(bid, ask).unwrap()
    }

    fn mark(atoms: i64) -> AccountingMark {
        AccountingMark::from_exact_atoms(i128::from(atoms) * MARK_ATOM_SCALE).unwrap()
    }

    fn close(value: Interval, expected: f64) {
        let slack = 1e-12 * expected.abs().max(1.0);
        assert!(value.lower - slack <= expected && expected <= value.upper + slack, "{value:?} vs {expected}");
    }

    /// q_t = 3, X 10000 → 10005, M 10003 → 10002, buy 2 at 9999 with its
    /// official fee F. D_X = 0.27 − F, D_M = 0.03 − F, Φ_t = −0.09,
    /// Φ_H = 0.15: D_X = D_M + Φ_H − Φ_t, and a direct X change that
    /// disagrees with the Mark-converted one is refused.
    #[test]
    fn x_wealth_is_mark_wealth_plus_the_basis_potential() {
        let contract = test_contract();
        let fee = MakerFee::new(&contract, 1_000_000).unwrap().official_execution(9999, 2).unwrap();
        let cash = execution_cash(&contract, 2, 9999, fee).unwrap();
        let (x_t, x_h) = (x(9999, 10001), x(10004, 10006));
        let (m_t, m_h) = (mark(10003), mark(10002));
        let d_x = wealth_change(
            x_t.inventory_value(&contract, 3).unwrap(), x_h.inventory_value(&contract, 5).unwrap(), cash,
        ).unwrap();
        let d_m = wealth_change(
            m_t.inventory_value(&contract, 3).unwrap(), m_h.inventory_value(&contract, 5).unwrap(), cash,
        ).unwrap();
        let phi_t = inventory_basis(&contract, 3, Some(x_t), Some(m_t)).unwrap();
        let phi_h = inventory_basis(&contract, 5, Some(x_h), Some(m_h)).unwrap();
        close(phi_t, -0.09);
        close(phi_h, 0.15);
        close(d_x.add(fee).unwrap(), 0.27);
        close(d_m.add(fee).unwrap(), 0.03);
        let reconciled = reconcile_wealth_change(d_x, d_m, phi_t, phi_h).unwrap();
        close(reconciled.add(fee).unwrap(), 0.27);
        // The same identity read as V_X = V_M − Φ at either end.
        close(d_x.sub(d_m).unwrap(), 0.24);
        close(phi_h.sub(phi_t).unwrap(), 0.24);
        // A wrong direct change (X held at its opening value) disagrees.
        let stale = wealth_change(
            x_t.inventory_value(&contract, 3).unwrap(), x_t.inventory_value(&contract, 5).unwrap(), cash,
        ).unwrap();
        assert!(reconcile_wealth_change(stale, d_m, phi_t, phi_h).is_err());
    }

    /// X is never filled from M: an exposed inventory without the economic
    /// BBO has no basis and no X reward; flat inventory has zero basis.
    #[test]
    fn missing_x_is_unknown_not_the_mark() {
        let contract = test_contract();
        assert!(inventory_basis(&contract, 3, None, Some(mark(10003))).unwrap_err().to_string().starts_with("Unknown"));
        assert!(economic_quote_change(&contract, 3, None, Some(x(9999, 10001))).is_err());
        assert!(economic_execution(&contract, 2, None, 9999, Interval::point(0.0)).is_err());
        assert_eq!(inventory_basis(&contract, 0, None, None).unwrap(), Interval::point(0.0));
    }

    /// Fees come from the account's frozen official schedule: no schedule,
    /// no fee law (never an assumed 0 or 2 bp). A fill split into
    /// executions rounds each execution: the per-lot envelope encloses the
    /// fee of every partition, while one identified execution rounds once.
    #[test]
    fn fees_follow_the_account_schedule_and_each_execution_rounds() {
        let mut contract = test_contract();
        let law = MakerFee::new(&contract, 1_000_000).unwrap();
        // 10 bp on 199.98 USDC = 0.19998, rounded to the cent outward.
        let whole = law.official_execution(9999, 2).unwrap();
        close(whole, 0.19998);
        assert!(whole.lower >= 0.19 - 1e-12 && whole.upper <= 0.20 + 1e-12);
        // Two executions of one lot: 0.09999 each, each rounded.
        let one = law.official_execution(9999, 1).unwrap();
        let split = one.scale(2.0).unwrap();
        let envelope = law.split_lot(9999).unwrap().scale(2.0).unwrap();
        for partition in [whole, split] {
            assert!(envelope.lower <= partition.lower && partition.upper <= envelope.upper);
        }
        assert!(split.upper > whole.upper || split.lower < whole.lower);
        // The taker law of the same schedule is a different rate.
        contract.fee_schedule.as_mut().unwrap().taker_fee_millibp = 50_000;
        close(MakerFee::taker(&contract, 1_000_000).unwrap().official_execution(9999, 2).unwrap(), 0.9999);
        // Without an eligible schedule no fee law exists.
        contract.fee_schedule = None;
        assert!(MakerFee::new(&contract, 1_000_000).is_err());
    }

    /// R_X charges the inventory just before each BBO jump, whatever its
    /// sign, and does not read the Mark: a still Mark does not remove it.
    /// Two jumps with a fill between them use the inventory current at each.
    #[test]
    fn running_risk_is_charged_on_both_inventory_signs_with_a_still_mark() {
        let contract = test_contract();
        let (a, b) = (x(9999, 10001), x(10001, 10003));
        let (long_cash, long_risk) = economic_quote_change(&contract, 4, Some(a), Some(b)).unwrap();
        let (short_cash, short_risk) = economic_quote_change(&contract, -4, Some(a), Some(b)).unwrap();
        close(long_cash, 0.08);
        close(short_cash, -0.08);
        close(long_risk, 0.0064);
        close(short_risk, 0.0064);
        assert_eq!(economic_quote_change(&contract, 0, None, None).unwrap(), (Interval::point(0.0), Interval::point(0.0)));
        // Jump on q = 4, sell 4 (flat), jump back: only the first jump is risk.
        let (_, after_fill) = economic_quote_change(&contract, 0, Some(b), Some(a)).unwrap();
        close(long_risk.add(after_fill).unwrap(), 0.0064);
    }

    /// r = D − μR − νᵀc is the one weighting, linear in the step so that
    /// b = b_D − μ b_R − νᵀ b_c and the sum of two steps scores as the sum.
    #[test]
    fn the_net_reward_is_one_linear_weighting() {
        let constraints = OperatingConstraints { running_risk: 0.5, resources: vec![0.001, 2e-6] };
        let step = |profit: f64, risk: f64, requests: f64, capital: f64| ValueVector {
            profit: Interval::point(profit),
            running_risk: Interval::point(risk),
            resources: [Interval::point(requests), Interval::point(capital)],
        };
        let a = step(0.27, 0.0064, 1.0, 1000.0);
        let b = step(-0.05, 0.01, 2.0, 0.0);
        close(constraints.score(&a).unwrap(), 0.27 - 0.0032 - 0.001 - 0.002);
        let sum = constraints.score(&a.add(&b).unwrap()).unwrap();
        close(sum, constraints.score(&a).unwrap().lower + constraints.score(&b).unwrap().lower);
        let bad = OperatingConstraints { running_risk: -1.0, resources: vec![0.0, 0.0] };
        assert!(bad.score(&a).is_err());
        assert!(OperatingConstraints { running_risk: 0.0, resources: vec![0.0] }.validate().is_err());
    }
}
