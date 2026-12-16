//! Economic ledger quantities for one event step (final design §4–5).
//!
//! Cash enters terminal wealth once. Request limits and capital usage
//! are accounted for by the request ledger and operating statistics.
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
                w.add(Interval::point(d))?.ln()?.sub(w.ln()?)
            };
            let lower_w = if change.lower < 0.0 { wealth.lower } else { wealth.upper };
            let upper_w = if change.upper < 0.0 { wealth.upper } else { wealth.lower };
            let lower = at(lower_w, change.lower)?;
            if lower_w == upper_w && change.lower == change.upper {
                lower
            } else {
                Interval::new(lower.lower, at(upper_w, change.upper)?.upper)?
            }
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

/// Version and arithmetic identity of the official fee schedule frozen by a
/// forecast. Empirical fee residuals are applicable only to this schedule
/// version and contract unit mapping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MakerFeeScheduleIdentity {
    pub version: u64,
    pub rate_millibp: i64,
    pub notional_multiplier: i128,
    pub tick_atoms: i64,
    pub lot_atoms: i64,
    pub finer: i128,
    pub coarser: i128,
    pub units_per_money: i128,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MakerFee {
    schedule_version: u64,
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
    fee_residual_rate: Interval,
}

/// A single eligibility read and one conversion to contract units.
/// The private residual affects the maker leg only.
#[derive(Clone, Copy)]
pub(crate) struct FeeCut {
    pub maker: MakerFee,
    pub until_ns: Option<u64>,
    taker_rate: i64,
}

impl FeeCut {
    pub fn new(contract: &Contract, now_ns: u64) -> Result<Self> {
        let (maker, fees) = MakerFee::official(contract, now_ns)?;
        let until_ns = fees.expires_ms.map(|ms| ms.checked_mul(1_000_000)
            .ok_or("fee schedule expiry overflow")).transpose()?;
        Ok(Self { maker, until_ns, taker_rate: fees.taker_fee_millibp })
    }

    pub fn valuation(self, residual: &super::model::FeeResidualLaw) -> Result<(MakerFee, MakerFee)> {
        if self.taker_rate < 0 {
            return Err("terminal protective taker execution cannot receive a fee rebate".into());
        }
        let taker = MakerFee { rate_millibp: self.taker_rate, fee_residual_rate: Interval::point(0.), ..self.maker };
        Ok((self.maker.with_fee_residual_law(residual)?, taker))
    }
}

impl MakerFee {
    pub fn new(contract: &Contract, now_ns: u64) -> Result<Self> {
        Ok(Self::official(contract, now_ns)?.0)
    }

    fn official(contract: &Contract, now_ns: u64) -> Result<(Self, &crate::contracts::FeeSchedule)> {
        let fees = contract.fee_schedule.as_ref()
            .filter(|fees| fees.usable_at(now_ns / 1_000_000))
            .ok_or("no eligible official fee schedule")?;
        let units = contract.units();
        let scale = fees.rounding_scale;
        let finer = 10_i128.checked_pow(u32::from(scale.saturating_sub(contract.money_decimals)))
            .ok_or("fee scale overflow")?;
        let coarser = 10_i128.checked_pow(u32::from(contract.money_decimals.saturating_sub(scale)))
            .ok_or("fee scale overflow")?;
        Ok((Self {
            schedule_version: fees.version,
            rate_millibp: fees.maker_fee_millibp,
            notional_multiplier: contract.notional_multiplier()?,
            tick_atoms: units.tick,
            lot_atoms: units.lot,
            finer, coarser,
            units_per_money: 10_i128.checked_pow(u32::from(scale)).ok_or("fee scale overflow")?,
            fee_residual_rate: Interval::point(0.0),
        }, fees))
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
    pub fn with_fee_residual_law(mut self, law: &super::model::FeeResidualLaw) -> Result<Self> {
        law.validate()?;
        if law.observations != 0 && law.schedule != Some(self.schedule_identity()) {
            return Err("fee residual belongs to a different schedule or unit mapping".into());
        }
        self.fee_residual_rate = law.observed_mean_rate;
        Ok(self)
    }

    /// The current official schedule's fee for an identified trade in
    /// settlement money, without the private empirical correction.
    pub fn official_execution(&self, price_atoms: i64, quantity_atoms: i64) -> Option<Interval> {
        if price_atoms <= 0 || quantity_atoms < 0 { return None; }
        // The private ledger compares against the official rate alone.
        // An exact zero cannot acquire a rounding charge or a residual here.
        if self.rate_millibp == 0 || quantity_atoms == 0 { return Some(Interval::point(0.)); }
        let notional_atoms = i128::from(price_atoms).checked_mul(i128::from(quantity_atoms))?
            .checked_mul(self.notional_multiplier)?;
        self.official_notional(notional_atoms)
    }

    pub(super) fn is_free(&self) -> bool {
        self.rate_millibp == 0 && self.fee_residual_rate == Interval::point(0.)
    }

    fn official_notional(&self, notional_atoms: i128) -> Option<Interval> {
        let numerator = notional_atoms.checked_mul(i128::from(self.rate_millibp))?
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
        if price_atoms <= 0 { return None; }
        let notional_atoms = i128::from(price_atoms).checked_mul(self.notional_multiplier)?;
        let official = self.official_notional(notional_atoms)?;
        if self.fee_residual_rate == Interval::point(0.) { return Some(official); }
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
        if price_ticks <= 0 { return None; }
        let price_atoms = price_ticks.checked_mul(self.tick_atoms)?;
        if self.is_free() { return Some(Interval::point(0.)); }
        self.fee_per_atom(price_atoms)?
            .mul(Interval::from_integer(i128::from(self.lot_atoms))).ok()
    }
}

#[test]
fn per_lot_valuation_covers_every_two_fill_partition() {
    for (finer, coarser) in [(1, 100), (1, 1), (100, 1)] {
        for rate in [-1000, 0, 1700, 5000] {
            let fee = MakerFee {
                schedule_version: 1, rate_millibp: rate, notional_multiplier: 1,
                tick_atoms: 1, lot_atoms: 12, finer, coarser, units_per_money: 100_000_000 * finer / coarser,
                fee_residual_rate: Interval::point(0.),
            };
            let price = 103_497;
            let lot = fee.split_lot(price).unwrap();
            for k in 0..=12 {
                let a = fee.official_execution(price, k).unwrap();
                let b = fee.official_execution(price, 12 - k).unwrap();
                let sum = a.add(b).unwrap();
                assert!(lot.lower <= sum.lower && sum.upper <= lot.upper);
            }
            if rate == 0 {
                assert_eq!(lot, Interval::point(0.));
                let free = MakerFee { notional_multiplier: 4, ..fee };
                assert_eq!(free.official_execution(i64::MAX, i64::MAX), Some(Interval::point(0.)));
                assert_eq!(free.official_execution(0, 1), None);
            }
            assert!(fee.official_execution(i64::MAX, -1).is_none());
            if rate != 0 {
                assert!(fee.official_execution(i64::MAX, i64::MAX).is_none());
            }
            let corrected = MakerFee { fee_residual_rate: Interval::point(0.125), ..fee };
            let notional = Interval::from_integer(i128::from(price))
                .div_positive(Interval::from_integer(100_000_000)).unwrap();
            let expected = fee.official_execution(price, 1).unwrap()
                .add(notional.mul(corrected.fee_residual_rate).unwrap()).unwrap();
            assert_eq!(corrected.fee_per_atom(price), Some(expected));
        }
    }
}

#[test]
fn fee_calibration_requires_the_frozen_identity() {
    use super::model::FeeResidualLaw;
    let fee = MakerFee {
        schedule_version: 2, rate_millibp: -100, notional_multiplier: 1,
        tick_atoms: 1, lot_atoms: 1, finer: 1, coarser: 1, units_per_money: 100_000_000,
        fee_residual_rate: Interval::point(0.0),
    };
    let mut law = FeeResidualLaw { observations: 1, ..FeeResidualLaw::ZERO };
    assert!(fee.with_fee_residual_law(&law).is_err());
    law.schedule = Some(fee.schedule_identity());
    assert_eq!(fee.with_fee_residual_law(&law).unwrap(), fee);
    law.observed_mean_rate = Interval::point(0.00001);
    let cut = FeeCut { maker: fee, until_ns: None, taker_rate: 200 };
    let (maker, taker) = cut.valuation(&law).unwrap();
    assert_eq!(maker.fee_residual_rate, law.observed_mean_rate);
    assert_eq!(taker, MakerFee { rate_millibp: 200, ..fee });
    assert!((FeeCut { taker_rate: -1, ..cut }).valuation(&law).is_err());
    law.schedule.as_mut().unwrap().version = 1;
    assert!(fee.with_fee_residual_law(&law).is_err());
    let mut old = serde_json::to_value(fee.schedule_identity()).unwrap();
    old.as_object_mut().unwrap().remove("version");
    assert!(serde_json::from_value::<MakerFeeScheduleIdentity>(old).is_err());
}

#[test]
fn zero_official_maker_and_booked_zero_do_not_change_terminal_charges() {
    use super::model::FeeResidualLaw;
    let maker = MakerFee {
        schedule_version: 2, rate_millibp: 0, notional_multiplier: 1,
        tick_atoms: 1, lot_atoms: 1, finer: 1, coarser: 1, units_per_money: 100_000_000,
        fee_residual_rate: Interval::point(0.),
    };
    let cut = FeeCut { maker, until_ns: None, taker_rate: 4000 };
    let mut law = FeeResidualLaw {
        schedule: Some(maker.schedule_identity()), observations: 1, ..FeeResidualLaw::ZERO
    };
    let (free, terminal) = cut.valuation(&law).unwrap();
    let px = 100_000_000;
    assert_eq!(free.split_lot(px), Some(Interval::point(0.)));
    assert_eq!(free.official_execution(px, 4), Some(Interval::point(0.)));
    assert!(free.split_lot(0).is_none());
    assert!(terminal.split_lot(px).unwrap().lower > 0.);
    law.observed_mean_rate = Interval::point(0.00001);
    let (corrected, same_terminal) = cut.valuation(&law).unwrap();
    assert!(corrected.split_lot(px).unwrap().lower > 0.);
    assert_eq!(same_terminal, terminal);
}
