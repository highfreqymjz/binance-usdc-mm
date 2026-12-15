//! Economic ledger quantities for one event step (final design §2, §8).
//!
//! `ValueVector` carries self-financing cash/profit, risk diagnostics and
//! resource usage. Economic rows carry the cash of the complete wealth
//! transition; values read it through the finite utility u(C/W) at the
//! current real wealth (FINAL_SYSTEM_DESIGN §2). Risk and resource
//! coordinates remain available for
//! diagnostics and legal-domain accounting, never as additive economic
//! penalties.
//!
//! Order of events. A step is accumulated in the order its events happen:
//! each BBO price move charges risk on the inventory immediately before
//! that move. A fill changes the inventory used by all later moves.
use super::interval::Interval;
use crate::{
    RESIDUAL_DECIMALS, Result,
    contracts::Contract,
    facts::{MARK_EXACT_SCALE, OfficialMark},
};
use serde::{Deserialize, Serialize};

/// Resource dimensions of `ValueVector::resources`, in order.
///
/// `venue_requests`: a diagnostic count of ordinary Post, Amend and Cancel
/// attempts. Request admission and protective reserves use the request ledger.
///
/// `capital_money_seconds`: position margin, working opening-order margin,
/// and the remaining positive fee liability reserved for those orders,
/// integrated over the modeled inventory and order path.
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

    /// Exact twice-mid for bounds on execution prices.
    pub(crate) fn twice_atoms(self) -> i128 {
        self.0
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

    pub(crate) fn inventory_value(self, contract: &Contract, position_atoms: i64) -> Result<Interval> {
        position_value(contract, position_atoms, self.0, MARK_ATOM_SCALE)
    }

    /// Funding uses the signed position and the Official Mark at settlement.
    pub(crate) fn funding_cash(
        self, contract: &Contract, position_atoms: i64, rate: Interval,
    ) -> Result<Interval> {
        self.inventory_value(contract, position_atoms)?.mul(rate)?.scale(-1.0)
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

/// Value the full support of one venue millisecond when fill order is
/// known within the private stream and the relative order of BBO jumps and
/// fills is unidentified. The quote variation is per squared quantity atom.
pub fn economic_batch_risk(
    variation: Interval,
    position: &mut i64,
    fills: impl IntoIterator<Item = i64>,
) -> Result<Interval> {
    variation.validate()?;
    if variation.lower < 0.0 {
        return Err("negative economic quote variation".into());
    }
    let mut inventory = *position;
    let mut minimum = inventory.unsigned_abs();
    let mut maximum = minimum;
    for fill in fills {
        inventory = inventory.checked_add(fill).ok_or("batch position overflow")?;
        minimum = minimum.min(inventory.unsigned_abs());
        maximum = maximum.max(inventory.unsigned_abs());
    }
    // All jumps have nonnegative weights. Placing every jump at the same
    // reachable fill prefix attains either extreme without changing order
    // within the quote stream or within the fill stream.
    let exposure = Interval::from_integer(i128::from(minimum))
        .hull(Interval::from_integer(i128::from(maximum)));
    let risk = variation.mul(exposure.square()?)?.max(Interval::point(0.0));
    *position = inventory;
    Ok(risk)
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

/// A wealth enclosure that is not strictly positive: no scale for the
/// utility u(C/W) and no realized log growth.
pub(crate) fn nonpositive_wealth_reason(wealth: Interval) -> &'static str {
    if wealth.upper <= 0.0 {
        "Unknown: nonpositive economic wealth"
    } else {
        "Unknown: wealth enclosure reaches zero"
    }
}

/// A reconciled wealth enclosure a decision reads its values at: valid and
/// strictly positive (the scale W of the utility u(C/W)).
pub(crate) fn positive_wealth(wealth: Interval) -> crate::Result<Interval> {
    wealth.validate()?;
    if wealth.lower <= 0.0 {
        return Err(nonpositive_wealth_reason(wealth).into());
    }
    Ok(wealth)
}

/// The realized log growth log(W'/W) of one capital-neutral change of
/// booked wealth, with the successor: the operating report's observed,
/// chain-linked performance on settled periods (`operating_report`). A
/// reporting statistic of realized wealth, not the economic objective
/// (the decision values are the finite utility u(C/W), §2).
pub fn log_wealth_transition(wealth: Interval, change: Interval) -> Result<(Interval, Interval)> {
    wealth.validate()?;
    change.validate()?;
    if wealth.lower <= 0.0 {
        return Err("Unknown: nonpositive starting wealth has no log growth".into());
    }
    let successor = wealth.add(change)?;
    if successor.lower <= 0.0 {
        return Err(nonpositive_wealth_reason(successor).into());
    }
    let growth = match change.div_positive(wealth) {
        Ok(relative) if relative.lower > -0.5 => relative.ln_1p()?,
        _ => {
            // g(W,d) increases in d; its derivative in W has the
            // opposite sign to d. Pair the extrema before subtracting
            // logs so the same starting wealth appears in both terms.
            let at = |w: f64, d: f64| -> Result<Interval> {
                let w = Interval::point(w);
                w.add(Interval::point(d))?.ln_positive()?.sub(w.ln_positive()?)
            };
            let lower_w = if change.lower < 0.0 { wealth.lower } else { wealth.upper };
            let upper_w = if change.upper < 0.0 { wealth.upper } else { wealth.lower };
            Interval::new(at(lower_w, change.lower)?.lower, at(upper_w, change.upper)?.upper)?
        }
    };
    Ok((successor, growth))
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

/// Enclosures for economic profit (money) and request count and capital-time
/// in their own units. Risk is not a separate
/// component: the value is a utility of terminal wealth, so the variation of
/// wealth is already priced there (no running-risk penalty or coefficient).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ValueVector {
    pub profit: Interval,
    pub resources: ResourceVector,
}
impl ValueVector {
    pub fn zero() -> Self {
        let zero = Interval::point(0.0);
        Self {
            profit: zero,
            resources: [zero; RESOURCE_COUNT],
        }
    }
    pub fn validate(&self) -> Result<()> {
        self.profit.validate()?;
        for resource in &self.resources {
            resource.validate()?;
        }
        Ok(())
    }
    /// Every operand interval is validated by the interval operation itself.
    fn combine(&self, other: &Self, op: fn(Interval, Interval) -> Result<Interval>) -> Result<Self> {
        Ok(Self {
            profit: op(self.profit, other.profit)?,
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
    pub(crate) fn exact_zero(self) -> bool {
        self.rate_millibp == 0 && self.fee_residual_rate == Interval::point(0.0)
    }

    pub(crate) fn absolute_fee_per_atom(self, maximum_price: i64, notional: Interval) -> Result<Interval> {
        let official = self.official_execution(maximum_price, 1).ok_or("Unknown: uncovered execution fee")?;
        let residual = self.fee_residual_rate;
        Interval::point(official.lower.abs().max(official.upper.abs()))
            .add(notional.scale(residual.lower.abs().max(residual.upper.abs()))?)
    }
    /// Upper bound in integer settlement atoms, including separate rounding
    /// on each possible partial fill. For a protective sweep the interval
    /// evaluator also allows one full fee quantum per quantity atom.
    pub(crate) fn collateral_debit(self, price: i64, unit: Interval, money: Interval,
        volume: i128, sweep: bool) -> Option<i128>
    {
        if volume < 0 { return None; }
        if volume == 0 || self.exact_zero() { return Some(0); }
        let mut fee = self.absolute_fee_per_atom(price, unit).ok()?;
        if sweep {
            let quantum = Interval::point(1.).div_positive(Interval::from_integer(self.units_per_money)).ok()?;
            fee = fee.add(quantum).ok()?;
        }
        let debit = fee.mul(money).ok()?.upper.ceil();
        if !(debit >= 0. && debit < i128::MAX as f64) { return None; }
        (debit as i128).checked_mul(volume)
    }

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
    fn fee_per_atom(&self, price_atoms: i64) -> Option<Interval> {
        let official = self.official_execution(price_atoms, 1)?;
        let notional_atoms = i128::from(price_atoms)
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

    /// A sweep identifies total notional but can trade at several prices.
    /// Rounding the average price's fee does not enclose separately
    /// rounded fills. The unrounded total is linear. At most one fee
    /// quantum per quantity atom can be lost or added, and the result is
    /// an integer number of quanta. Integral rates on the execution grid
    /// incur no rounding. Only the uncalibrated taker schedule applies.
    pub(crate) fn sweep_fee(self, notional: Interval, atoms: i64) -> Result<Interval> {
        if self.rate_millibp < 0 || atoms <= 0 || self.fee_residual_rate != Interval::point(0.0)
            || notional.lower <= 0.0 || self.units_per_money <= 0
        {
            return Err("Unknown: invalid taker fee basis".into());
        }
        if self.rate_millibp == 0 { return Ok(Interval::point(0.0)); }
        let units = Interval::from_integer(self.units_per_money);
        let rate = i128::from(self.rate_millibp);
        let denominator = crate::contracts::FEE_RATE_DENOMINATOR;
        let raw = notional.mul(units)?.mul(Interval::from_integer(rate))?
            .div_positive(Interval::from_integer(denominator))?;
        let exact = i128::from(self.tick_atoms).checked_mul(self.notional_multiplier)
            .and_then(|v| v.checked_mul(rate)).and_then(|v| v.checked_mul(self.finer))
            .zip(denominator.checked_mul(self.coarser))
            .is_some_and(|(n, d)| d > 0 && n % d == 0);
        if exact { return raw.div_positive(units); }
        let count = Interval::from_integer(i128::from(atoms));
        let low = raw.sub(count)?.lower.ceil().max(0.0);
        let high = raw.add(count)?.upper.floor();
        Interval::new(low, high)?.div_positive(units)
    }

    /// Per-lot valuation with an envelope for official fee rounding under
    /// every execution partition, plus the same historical mean correction.
    /// floor(mx) >= m floor(x) and ceil(mx) <= m ceil(x) for integer m.
    pub fn split_lot(&self, price_ticks: i64) -> Option<Interval> {
        self.fee_per_atom(price_ticks.checked_mul(self.tick_atoms)?)?
            .mul(Interval::from_integer(i128::from(self.lot_atoms))).ok()
    }
}

#[test]
fn collateral_debit_encloses_every_split_at_the_fee_lattice() {
    let money = Interval::point(100_000_000.);
    for (finer,coarser) in [(1,100),(1,1),(100,1)] {
        for rate in [-1000,0,1700,5000] {
            let fee = MakerFee {
                schedule_version: None, rate_millibp:rate, notional_multiplier:1,
                tick_atoms:1, lot_atoms:1, finer, coarser, units_per_money:100_000_000*finer/coarser,
                fee_residual_rate:Interval::point(0.),
            };
            let price = 103_497;
            let unit = Interval::from_integer(price.into()).div_positive(money).unwrap();
            for sweep in [false,true] {
                if sweep && rate < 0 { continue; }
                let debit = fee.collateral_debit(price,unit,money,12,sweep).unwrap();
                let cost = |n:i64| {
                    if n == 0 { return 0; }
                    let amount = if sweep {
                        fee.sweep_fee(unit.scale(n as f64).unwrap(),n).unwrap()
                    } else { fee.split_lot(price).unwrap().scale(n as f64).unwrap() };
                    amount.mul(money).unwrap().upper.ceil().max(0.) as i128
                };
                for k in 0..=12 { assert!(cost(k)+cost(12-k)<=debit); }
                if rate == 0 { assert_eq!(debit,0); }
                else { assert!(fee.collateral_debit(price,unit,money,i128::MAX,sweep).is_none()); }
            }
        }
    }
}
