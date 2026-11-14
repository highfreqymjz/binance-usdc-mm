//! Path accounting in money atoms on mm-core's exact ledger.
//!
//! Cash, fees, funding and operating cost are integers of `10^-money_decimals`
//! settlement currency. Fees are signed (positive a cost, negative a rebate)
//! and computed exactly from a rate in 1e-7 (millibasis points, the unit of
//! `mm_core::contracts::FeeSchedule`), booked as whole atoms plus the exact
//! residual the ledger carries. The target fee case is a Binance USDC
//! perpetual: maker rate 0 and the taker rate an explicit input.
//!
//! Final wealth values open inventory at the price it can actually be
//! closed at: walking the external depth of the true book (own orders are
//! cancelled at the session end), which charges the half spread and impact,
//! minus the taker fee on that notional. Not enough depth is an error, not a
//! mid-price fallback. Drawdown points that exceed the depth are bounded,
//! not valued, by [`DepthExtrapolation`] (an adverse curve beyond the
//! window, for the upper bound on the drawdown only).

use crate::book::{Book, Side};
use mm_core::{RESIDUAL_DECIMALS, Result, Units};
use mm_core::{
    contracts::FEE_RATE_DENOMINATOR,
    ledger::{Ledger, Trade},
};
use serde::{Deserialize, Serialize};

/// How simulated ticks and lots map to the contract's decimal units.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractSpec {
    pub symbol: String,
    pub price_decimals: u8,
    pub quantity_decimals: u8,
    /// Price atoms per tick and quantity atoms per lot.
    pub tick_atoms: i64,
    pub lot_atoms: i64,
    pub money_decimals: u8,
    /// Linear contract multiplier applied to price × quantity.
    #[serde(default = "one")]
    pub multiplier_numerator: i128,
    #[serde(default = "one")]
    pub multiplier_denominator: i128,
}

fn one() -> i128 {
    1
}

impl ContractSpec {
    pub fn validate(&self) -> Result<()> {
        if self.tick_atoms <= 0 || self.lot_atoms <= 0 {
            return Err("contract tick and lot must be positive".into());
        }
        self.multiplier()?;
        Ok(())
    }

    /// A USDC-settled linear perpetual: price in 0.01 USDC ticks, 0.001
    /// contract lots, money in 1e-6 USDC atoms.
    pub fn usdc_linear() -> Self {
        Self {
            symbol: "SIMUSDC".into(),
            price_decimals: 2,
            quantity_decimals: 3,
            tick_atoms: 1,
            lot_atoms: 1,
            money_decimals: 6,
            multiplier_numerator: 1,
            multiplier_denominator: 1,
        }
    }
    pub fn from_contract(contract: &mm_core::contracts::Contract) -> Result<Self> {
        let units = contract.units();
        let out = Self {
            symbol: contract.identity.instrument.clone(),
            price_decimals: units.price_decimals,
            quantity_decimals: units.quantity_decimals,
            tick_atoms: units.tick,
            lot_atoms: units.lot,
            money_decimals: contract.money_decimals,
            multiplier_numerator: contract.multiplier_numerator,
            multiplier_denominator: contract.multiplier_denominator,
        };
        out.validate()?;
        Ok(out)
    }
    pub fn units(&self) -> Units {
        Units {
            price_decimals: self.price_decimals,
            quantity_decimals: self.quantity_decimals,
            tick: self.tick_atoms,
            lot: self.lot_atoms,
        }
    }
    /// Money atoms per (price atom x quantity atom).
    pub fn multiplier(&self) -> Result<i128> {
        if self.money_decimals > RESIDUAL_DECIMALS {
            return Err("money scale is finer than the supported residual unit".into());
        }
        if self.multiplier_numerator <= 0 || self.multiplier_denominator <= 0 {
            return Err("contract multiplier must be positive".into());
        }
        let exponent = i32::from(self.money_decimals)
            - i32::from(self.price_decimals)
            - i32::from(self.quantity_decimals);
        let (decimal_numerator, decimal_denominator) = if exponent >= 0 {
            (
                10i128
                    .checked_pow(exponent as u32)
                    .ok_or("contract multiplier scale overflow")?,
                1,
            )
        } else {
            (
                1,
                10i128
                    .checked_pow((-exponent) as u32)
                    .ok_or("contract multiplier scale overflow")?,
            )
        };
        let scaled_numerator = decimal_numerator
            .checked_mul(self.multiplier_numerator)
            .ok_or("contract multiplier overflow")?;
        let scaled_denominator = decimal_denominator
            .checked_mul(self.multiplier_denominator)
            .ok_or("contract multiplier overflow")?;
        if scaled_numerator % scaled_denominator != 0 {
            return Err("money scale cannot exactly represent contract notional".into());
        }
        let multiplier = scaled_numerator / scaled_denominator;
        if multiplier <= 0 {
            return Err("contract notional multiplier must be positive".into());
        }
        Ok(multiplier)
    }
    /// Notional in money atoms of `lots` at `price` ticks.
    pub fn notional(&self, price: i64, lots: i64) -> Result<i128> {
        if self.tick_atoms <= 0 || self.lot_atoms <= 0 || price <= 0 {
            return Err("contract notional requires positive tick, lot, and price".into());
        }
        let price_atoms = i128::from(price)
            .checked_mul(i128::from(self.tick_atoms))
            .ok_or("notional overflow")?;
        let quantity_atoms = i128::from(lots)
            .checked_mul(i128::from(self.lot_atoms))
            .ok_or("notional overflow")?;
        self.notional_atoms(price_atoms, quantity_atoms)
    }

    /// Notional in money atoms from the contract's raw price and quantity atoms.
    pub fn notional_atoms(&self, price_atoms: i128, quantity_atoms: i128) -> Result<i128> {
        let multiplier = self.multiplier()?;
        price_atoms
            .checked_mul(quantity_atoms)
            .and_then(|x| x.checked_mul(multiplier))
            .ok_or_else(|| "notional overflow".into())
    }
}

/// Fee rates in 1e-7 (millibasis points). Maker may be zero or negative.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeeRates {
    pub maker_millibp: i64,
    pub taker_millibp: i64,
}

impl FeeRates {
    /// Binance USDC-margined perpetual maker rate 0; the taker rate must be
    /// supplied (it depends on the account tier and is not assumed here).
    pub fn binance_usdc_perpetual(taker_millibp: i64) -> Self {
        Self {
            maker_millibp: 0,
            taker_millibp,
        }
    }
    pub fn validate(&self) -> Result<()> {
        if self.maker_millibp.unsigned_abs() > 10_000_000
            || !(0..=10_000_000).contains(&self.taker_millibp)
        {
            return Err("fee rate outside the supported domain".into());
        }
        Ok(())
    }
}

/// `amount * rate / 1e7` as whole money atoms (nearest, ties away from zero)
/// and the exact residual in 1e-18 money units.
pub fn rate_amount(
    amount_atoms: i128,
    rate_millibp: i64,
    money_decimals: u8,
) -> Result<(i128, i128)> {
    let fine_per_atom = 10i128.pow(u32::from(RESIDUAL_DECIMALS - money_decimals));
    let fine = amount_atoms
        .checked_mul(i128::from(rate_millibp))
        .and_then(|x| x.checked_mul(fine_per_atom))
        .ok_or("fee overflow")?;
    if fine % FEE_RATE_DENOMINATOR != 0 {
        return Err("fee not exact at the residual scale".into());
    }
    let fine = fine / FEE_RATE_DENOMINATOR;
    let (q, r) = (fine / fine_per_atom, fine % fine_per_atom);
    let atoms = if r.abs() * 2 >= fine_per_atom {
        q + r.signum()
    } else {
        q
    };
    Ok((atoms, fine - atoms * fine_per_atom))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Liquidity {
    Maker,
    Taker,
}

/// Executable close of a position against the external depth of a book.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitValue {
    /// Signed cash from closing: positive when selling a long.
    pub proceeds_atoms: i128,
    pub taker_fee_atoms: i128,
}

pub fn exit_value(
    book: &Book,
    contract: &ContractSpec,
    fees: &FeeRates,
    position: i64,
) -> Result<ExitValue> {
    fees.validate()?;
    contract.validate()?;
    if position == 0 {
        return Ok(ExitValue {
            proceeds_atoms: 0,
            taker_fee_atoms: 0,
        });
    }
    let side = if position > 0 { Side::Bid } else { Side::Ask };
    let mut left = position
        .checked_abs()
        .ok_or("exit position magnitude overflow")?;
    let mut notional = 0i128;
    for (price, _, external) in book.levels(side) {
        if external == 0 {
            continue;
        }
        let n = left.min(external);
        notional = notional
            .checked_add(contract.notional(price, n)?)
            .ok_or("exit notional overflow")?;
        left -= n;
        if left == 0 {
            break;
        }
    }
    if left > 0 {
        return Err("exit exceeds the book's external depth".into());
    }
    // Round the exit fee up: never understate a cost that is not yet paid.
    let (mut fee, residual) = rate_amount(notional, fees.taker_millibp, contract.money_decimals)?;
    if residual > 0 {
        fee = fee.checked_add(1).ok_or("exit fee overflow")?;
    }
    Ok(ExitValue {
        proceeds_atoms: if position > 0 {
            notional
        } else {
            notional.checked_neg().ok_or("exit proceeds overflow")?
        },
        taker_fee_atoms: fee,
    })
}

/// How the part of an exit beyond the visible external depth is valued.
///
/// The closed world keeps external orders only within `window` ticks of the
/// best price of a side, so a position larger than that side's external
/// depth has no price in the book. The rule here prices it against the
/// strategy: the extrapolated lots start one tick beyond the window
/// (`best -/+ (window + 1)`, or one tick beyond the deepest external level
/// when that is further) and continue outward at `lots` lots per
/// `per_ticks` ticks, so the j-th extrapolated lot (j = 1, 2, ...) sits
/// `ceil(j * per_ticks / lots) - 1` ticks beyond that start. The density is
/// a low quantile of the external depth per tick observed on the
/// scenario's calibration paths (see `scenarios::calibrate_exit_depth`).
/// The taker fee is charged on the whole notional and rounded up.
///
/// This is a bound under one assumption: that liquidity beyond the window is
/// at least that thin quantile's density. It is not the price the position
/// would get, and nothing is valued at the mid or at zero cost.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepthExtrapolation {
    pub window: i64,
    pub lots: i64,
    pub per_ticks: i64,
}

impl DepthExtrapolation {
    pub fn validate(&self) -> Result<()> {
        if self.window < 0 || self.lots < 1 || self.per_ticks < 1 {
            return Err("depth extrapolation needs window >= 0 and a positive density".into());
        }
        Ok(())
    }

    /// Ticks beyond the extrapolation start of the j-th extrapolated lot.
    pub fn offset(&self, j: i64) -> Result<i64> {
        self.validate()?;
        if j <= 0 {
            return Err("depth extrapolation index must be positive".into());
        }
        let numerator = j
            .checked_mul(self.per_ticks)
            .and_then(|value| value.checked_add(self.lots - 1))
            .ok_or("depth extrapolation offset overflow")?;
        numerator
            .checked_div(self.lots)
            .and_then(|value| value.checked_sub(1))
            .ok_or_else(|| "depth extrapolation offset overflow".into())
    }
}

/// Executable close valued from both sides when the position may exceed the
/// visible external depth (see [`DepthExtrapolation`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExitRange {
    /// The extrapolated lots on the strategy-adverse curve, fee rounded up:
    /// a lower bound on the exit value under the depth assumption.
    pub low: ExitValue,
    /// The extrapolated lots all one tick beyond the deepest external level,
    /// fee rounded down: an upper bound in the closed world, where no
    /// external lot rests beyond the visible ones.
    pub high: ExitValue,
    /// Lots beyond the visible external depth (0: low and high both equal
    /// [`exit_value`]).
    pub extrapolated_lots: i64,
}

impl ExitValue {
    /// Proceeds less the fee: what the close adds to cash.
    pub fn net_atoms(&self) -> Result<i128> {
        self.proceeds_atoms
            .checked_sub(self.taker_fee_atoms)
            .ok_or_else(|| "exit net proceeds overflow".into())
    }
}

fn taker_fee(notional: i128, fees: &FeeRates, contract: &ContractSpec, up: bool) -> Result<i128> {
    let (fee, residual) = rate_amount(notional, fees.taker_millibp, contract.money_decimals)?;
    Ok(match (up, residual.signum()) {
        (true, 1) => fee.checked_add(1).ok_or("taker fee rounding overflow")?,
        (false, -1) => fee.checked_sub(1).ok_or("taker fee rounding overflow")?,
        _ => fee,
    })
}

/// [`exit_value`] that also values the lots beyond the visible external
/// depth, from below and from above (see [`ExitRange`]).
pub fn exit_range(
    book: &Book,
    contract: &ContractSpec,
    fees: &FeeRates,
    position: i64,
    x: &DepthExtrapolation,
) -> Result<ExitRange> {
    x.validate()?;
    fees.validate()?;
    contract.validate()?;
    if position == 0 {
        let zero = ExitValue {
            proceeds_atoms: 0,
            taker_fee_atoms: 0,
        };
        return Ok(ExitRange {
            low: zero,
            high: zero,
            extrapolated_lots: 0,
        });
    }
    let side = if position > 0 { Side::Bid } else { Side::Ask };
    // Price steps away from the touch: down for bids, up for asks.
    let away = if position > 0 { -1 } else { 1 };
    let mut left = position
        .checked_abs()
        .ok_or("exit-range position magnitude overflow")?;
    let mut visible = 0i128;
    let (mut best, mut deepest) = (None, None);
    for (price, _, external) in book.levels(side) {
        if external == 0 {
            continue;
        }
        best.get_or_insert(price);
        deepest = Some(price);
        let n = left.min(external);
        visible = visible
            .checked_add(contract.notional(price, n)?)
            .ok_or("visible exit notional overflow")?;
        left -= n;
        if left == 0 {
            break;
        }
    }
    let (mut low, mut high) = (visible, visible);
    if left > 0 {
        let (best, deepest) = best
            .zip(deepest)
            .ok_or("no external depth to value an exit")?;
        let beyond_deepest = deepest
            .checked_add(away)
            .ok_or("exit extrapolation price overflow")?;
        let window_ticks = x
            .window
            .checked_add(1)
            .and_then(|ticks| ticks.checked_mul(away))
            .ok_or("exit extrapolation window overflow")?;
        let beyond_window = best
            .checked_add(window_ticks)
            .ok_or("exit extrapolation price overflow")?;
        let start = if away < 0 {
            beyond_deepest.min(beyond_window)
        } else {
            beyond_deepest.max(beyond_window)
        };
        for j in 1..=left {
            let offset = x
                .offset(j)?
                .checked_mul(away)
                .ok_or("exit extrapolation price overflow")?;
            let price = start
                .checked_add(offset)
                .ok_or("exit extrapolation price overflow")?;
            if price <= 0 {
                return Err("extrapolated exit price is not positive".into());
            }
            low = low
                .checked_add(contract.notional(price, 1)?)
                .ok_or("extrapolated exit notional overflow")?;
        }
        high = high
            .checked_add(contract.notional(beyond_deepest, left)?)
            .ok_or("extrapolated exit notional overflow")?;
    }
    let value = |notional: i128, adverse: bool| -> Result<ExitValue> {
        Ok(ExitValue {
            proceeds_atoms: if position > 0 {
                notional
            } else {
                notional.checked_neg().ok_or("exit proceeds overflow")?
            },
            taker_fee_atoms: taker_fee(notional, fees, contract, adverse)?,
        })
    };
    // The adverse curve is the smaller notional to sell a long and the
    // larger notional to buy back a short; either way the lower value.
    Ok(ExitRange {
        low: value(low, true)?,
        // Fully visible: both are the executable value, fee rounded up as
        // in `exit_value`.
        high: value(high, left == 0)?,
        extrapolated_lots: left,
    })
}

/// The true account of one strategy on one path.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Account {
    pub ledger: Ledger,
    pub contract: ContractSpec,
    pub fees: FeeRates,
    pub start_cash: i128,
    pub fees_atoms: i128,
    pub funding_atoms: i128,
    pub filled_lots: i64,
    next_trade_id: u64,
}

impl Account {
    pub fn new(contract: ContractSpec, fees: FeeRates, start_cash: i128) -> Result<Self> {
        fees.validate()?;
        contract.validate()?;
        let ledger = Ledger::with_money_scale(
            contract.symbol.clone(),
            start_cash,
            &contract.units(),
            contract.money_decimals,
        )?;
        Ok(Self {
            ledger,
            contract,
            fees,
            start_cash,
            fees_atoms: 0,
            funding_atoms: 0,
            filled_lots: 0,
            next_trade_id: 1,
        })
    }

    pub fn position_lots(&self) -> i64 {
        self.ledger.position / self.contract.lot_atoms
    }

    pub fn cash(&self) -> i128 {
        self.ledger.cash_product_atoms
    }

    /// Cash for economic valuation: include all fee and funding residuals,
    /// then round down once to a money atom. `cash()` remains the booked
    /// balance; summing individually rounded bookings can drift by many atoms.
    pub fn economic_cash(&self) -> Result<i128> {
        self.ledger.risk_cash(self.contract.money_decimals)
    }

    /// Exact fees in 10^-18 settlement-currency units, including residuals.
    pub fn fees_fine(&self) -> Result<i128> {
        let scale = RESIDUAL_DECIMALS
            .checked_sub(self.contract.money_decimals)
            .ok_or("money unit finer than the residual unit")?;
        self.fees_atoms
            .checked_mul(10i128.pow(u32::from(scale)))
            .and_then(|atoms| atoms.checked_add(self.ledger.fee_residual()))
            .ok_or_else(|| "exact fee total overflow".into())
    }

    /// Book a fill; returns (trade id, fee atoms, fee residual).
    pub fn fill(
        &mut self,
        side: Side,
        price: i64,
        lots: i64,
        liquidity: Liquidity,
    ) -> Result<(u64, i128, i128)> {
        if price <= 0 || lots <= 0 {
            return Err("simulated fill requires positive price and lots".into());
        }
        let notional = self.contract.notional(price, lots)?;
        let rate = match liquidity {
            Liquidity::Maker => self.fees.maker_millibp,
            Liquidity::Taker => self.fees.taker_millibp,
        };
        let (fee, residual) = rate_amount(notional, rate, self.contract.money_decimals)?;
        let id = self.next_trade_id;
        let next_trade_id = id.checked_add(1).ok_or("simulated trade id overflow")?;
        let quantity = lots
            .checked_mul(self.contract.lot_atoms)
            .ok_or("simulated trade quantity overflow")?;
        let price_atoms = price
            .checked_mul(self.contract.tick_atoms)
            .ok_or("simulated trade price overflow")?;
        let fees_atoms = self
            .fees_atoms
            .checked_add(fee)
            .ok_or("simulated fee total overflow")?;
        let filled_lots = self
            .filled_lots
            .checked_add(lots)
            .ok_or("simulated filled-lot total overflow")?;
        self.ledger.trade(Trade {
            symbol: self.contract.symbol.clone(),
            id,
            side: i64::from(side.sign()),
            quantity,
            price: price_atoms,
            fee: Some(fee),
            fee_residual: residual,
        })?;
        self.next_trade_id = next_trade_id;
        self.fees_atoms = fees_atoms;
        self.filled_lots = filled_lots;
        Ok((id, fee, residual))
    }

    /// Funding at `mark` ticks with `rate_millibp` (positive: longs pay).
    pub fn funding(&mut self, id: &str, mark: i64, rate_millibp: i64) -> Result<(i128, i128)> {
        let lots = self.position_lots();
        let magnitude = lots
            .checked_abs()
            .ok_or("funding position magnitude overflow")?;
        let value = self
            .contract
            .notional(mark, magnitude)?
            .checked_mul(i128::from(lots.signum()))
            .ok_or("funding notional overflow")?;
        let (paid, residual) = rate_amount(value, rate_millibp, self.contract.money_decimals)?;
        let cash_delta = paid.checked_neg().ok_or("funding cash delta overflow")?;
        let residual_delta = residual.checked_neg().ok_or("funding residual overflow")?;
        let funding_atoms = self
            .funding_atoms
            .checked_sub(paid)
            .ok_or("funding total overflow")?;
        self.ledger
            .cash_event(id.into(), cash_delta, residual_delta)?;
        self.funding_atoms = funding_atoms;
        Ok((cash_delta, residual_delta))
    }

    /// Wealth if the position were closed now against `book`.
    pub fn executable_wealth(&self, book: &Book) -> Result<i128> {
        let exit = exit_value(book, &self.contract, &self.fees, self.position_lots())?;
        self.economic_cash()?
            .checked_add(exit.proceeds_atoms)
            .and_then(|cash| cash.checked_sub(exit.taker_fee_atoms))
            .ok_or_else(|| "executable wealth overflow".into())
    }

    /// Wealth range if the position were closed now against `book`, the
    /// lots beyond its external depth valued by `x` (see [`ExitRange`]):
    /// (low, high, extrapolated lots).
    pub fn wealth_range(&self, book: &Book, x: &DepthExtrapolation) -> Result<(i128, i128, i64)> {
        let r = exit_range(book, &self.contract, &self.fees, self.position_lots(), x)?;
        let cash = self.economic_cash()?;
        Ok((
            cash.checked_add(r.low.net_atoms()?)
                .ok_or("low executable wealth overflow")?,
            cash.checked_add(r.high.net_atoms()?)
                .ok_or("high executable wealth overflow")?,
            r.extrapolated_lots,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SimTime, book::Owner};

    #[test]
    fn rate_amount_is_exact_and_signed() {
        // 1000 USDC = 1e9 atoms; 4 bp = 4_000 millibp.
        assert_eq!(rate_amount(1_000_000_000, 4_000, 6).unwrap(), (400_000, 0));
        assert_eq!(rate_amount(1_000_000_000, 0, 6).unwrap(), (0, 0));
        assert_eq!(
            rate_amount(1_000_000_000, -1_000, 6).unwrap(),
            (-100_000, 0)
        );
        // 3 atoms x 1 bp = 0.0003 atoms -> 0 atoms, residual 0.0003e12.
        assert_eq!(rate_amount(3, 1_000, 6).unwrap(), (0, 300_000_000));
    }

    #[test]
    fn fills_book_cash_fee_and_position_in_atoms() {
        let c = ContractSpec::usdc_linear();
        let mut a = Account::new(c.clone(), FeeRates::binance_usdc_perpetual(4_000), 0).unwrap();
        // Buy 2 lots at 100000 ticks (1000.00) as maker.
        a.fill(Side::Bid, 100_000, 2, Liquidity::Maker).unwrap();
        assert_eq!(a.position_lots(), 2);
        assert_eq!(a.cash(), -c.notional(100_000, 2).unwrap());
        assert_eq!(a.fees_atoms, 0);
        a.fill(Side::Ask, 100_001, 2, Liquidity::Taker).unwrap();
        let fee = rate_amount(c.notional(100_001, 2).unwrap(), 4_000, 6)
            .unwrap()
            .0;
        assert!(fee > 0);
        assert_eq!(a.cash(), c.notional(1, 2).unwrap() - fee);
        // A maker rebate is negative fee and raises cash.
        let mut r = Account::new(
            c.clone(),
            FeeRates {
                maker_millibp: -500,
                taker_millibp: 4_000,
            },
            0,
        )
        .unwrap();
        r.fill(Side::Bid, 100_000, 1, Liquidity::Maker).unwrap();
        assert!(r.fees_atoms < 0);
        assert_eq!(r.cash(), -c.notional(100_000, 1).unwrap() - r.fees_atoms);
    }

    #[test]
    fn exit_walks_external_depth_not_the_mid() {
        let c = ContractSpec::usdc_linear();
        let fees = FeeRates::binance_usdc_perpetual(4_000);
        let mut b = Book::new();
        b.submit_limit(1, Owner::External, Side::Bid, 99, 2, true, SimTime(0))
            .unwrap();
        b.submit_limit(2, Owner::External, Side::Bid, 97, 5, true, SimTime(0))
            .unwrap();
        b.submit_limit(3, Owner::Own, Side::Bid, 98, 9, true, SimTime(0))
            .unwrap();
        b.submit_limit(4, Owner::External, Side::Ask, 101, 5, true, SimTime(0))
            .unwrap();
        let e = exit_value(&b, &c, &fees, 4).unwrap();
        // 2 at 99 and 2 at 97 (own lots at 98 are not exit liquidity).
        assert_eq!(
            e.proceeds_atoms,
            c.notional(99, 2).unwrap() + c.notional(97, 2).unwrap()
        );
        assert!(e.proceeds_atoms < c.notional(100, 4).unwrap());
        assert!(e.taker_fee_atoms > 0);
        assert!(exit_value(&b, &c, &fees, 8).is_err());
        let s = exit_value(&b, &c, &fees, -3).unwrap();
        assert_eq!(s.proceeds_atoms, -c.notional(101, 3).unwrap());
    }

    /// Lots beyond the visible external depth are priced on the adverse
    /// curve for the low value (from one tick beyond the window, at the
    /// calibrated density, fee rounded up) and one tick beyond the deepest
    /// external level for the high value; within the depth both equal the
    /// executable value. Never at the mid or at zero cost.
    #[test]
    fn exit_range_extrapolates_beyond_the_window() {
        let c = ContractSpec::usdc_linear();
        let fees = FeeRates::binance_usdc_perpetual(4_000);
        let mut b = Book::new();
        b.submit_limit(1, Owner::External, Side::Bid, 99, 2, true, SimTime(0))
            .unwrap();
        b.submit_limit(2, Owner::External, Side::Bid, 97, 5, true, SimTime(0))
            .unwrap();
        b.submit_limit(3, Owner::Own, Side::Bid, 98, 9, true, SimTime(0))
            .unwrap();
        b.submit_limit(4, Owner::External, Side::Ask, 101, 5, true, SimTime(0))
            .unwrap();
        // Window 3, half a lot per tick: two ticks per extrapolated lot.
        let x = DepthExtrapolation {
            window: 3,
            lots: 2,
            per_ticks: 4,
        };
        assert_eq!(
            (
                x.offset(1).unwrap(),
                x.offset(2).unwrap(),
                x.offset(3).unwrap()
            ),
            (1, 3, 5)
        );
        let n = |p, q| c.notional(p, q).unwrap();
        let up = |v: i128| {
            let (f, r) = rate_amount(v, 4_000, 6).unwrap();
            f + i128::from(r > 0)
        };
        let down = |v: i128| {
            let (f, r) = rate_amount(v, 4_000, 6).unwrap();
            f - i128::from(r < 0)
        };
        // Long 10: 7 visible (2 at 99, 5 at 97), 3 beyond. The curve starts
        // at 99 - 4 = 95 (further than 97 - 1): 94, 92, 90.
        let r = exit_range(&b, &c, &fees, 10, &x).unwrap();
        assert_eq!(r.extrapolated_lots, 3);
        let low = n(99, 2) + n(97, 5) + n(94, 1) + n(92, 1) + n(90, 1);
        assert_eq!(r.low.proceeds_atoms, low);
        assert_eq!(r.low.taker_fee_atoms, up(low));
        let high = n(99, 2) + n(97, 5) + n(96, 3);
        assert_eq!(r.high.proceeds_atoms, high);
        assert_eq!(r.high.taker_fee_atoms, down(high));
        assert!(r.low.net_atoms().unwrap() < r.high.net_atoms().unwrap());
        // Below the mid-price value of the whole position, fee or not.
        assert!(r.low.net_atoms().unwrap() < n(100, 10) - up(n(100, 10)));
        // Short 8: 5 visible at 101, 3 beyond from 101 + 4 = 105: 106, 108, 110.
        let s = exit_range(&b, &c, &fees, -8, &x).unwrap();
        let cost = n(101, 5) + n(106, 1) + n(108, 1) + n(110, 1);
        assert_eq!(s.low.proceeds_atoms, -cost);
        assert_eq!(s.low.taker_fee_atoms, up(cost));
        assert_eq!(s.high.proceeds_atoms, -(n(101, 5) + n(102, 3)));
        assert!(s.low.net_atoms().unwrap() < s.high.net_atoms().unwrap());
        // Within the visible depth: both are the executable value.
        for q in [4, -3, 0] {
            let r = exit_range(&b, &c, &fees, q, &x).unwrap();
            let e = exit_value(&b, &c, &fees, q).unwrap();
            assert_eq!((r.low, r.high, r.extrapolated_lots), (e, e, 0));
        }
        // A thinner density prices the extrapolated lots lower.
        let thin = DepthExtrapolation { lots: 1, ..x };
        let t = exit_range(&b, &c, &fees, 10, &thin).unwrap();
        assert!(t.low.net_atoms().unwrap() < r.low.net_atoms().unwrap());
        assert!(exit_range(&b, &c, &fees, 10, &DepthExtrapolation { lots: 0, ..x }).is_err());
    }

    /// Review: the range brackets the executable value of every book that
    /// meets the stated depth assumption. Random visible books (external
    /// lots within the window, own lots mixed in), random positions beyond
    /// the visible depth and random densities; the open world adds
    /// external lots beyond the window, the j-th no further out than the
    /// curve puts it. `exit_value` on that open book (the real walk) must
    /// lie in [low, high]; with the lots exactly on the curve it equals
    /// low, fee included. Long and short.
    #[test]
    fn review_exit_range_brackets_every_book_meeting_the_assumption() {
        use mm_core::joint::numeric::Random;
        let c = ContractSpec::usdc_linear();
        let fees = FeeRates::binance_usdc_perpetual(4_000);
        let mut rng = Random::new(20261113);
        let mut pick = |n: i64| ((rng.uniform() * n as f64) as i64).min(n - 1);
        let mut strictly_inside = 0;
        for case in 0..600 {
            let long = case % 2 == 0;
            let (side, away) = if long {
                (Side::Bid, -1)
            } else {
                (Side::Ask, 1)
            };
            let x = DepthExtrapolation {
                window: 1 + pick(12),
                lots: 1 + pick(6),
                per_ticks: 1 + pick(14),
            };
            let best = 5_000 + pick(100);
            let mut b = Book::new();
            let mut id = 0;
            let mut add = |b: &mut Book, owner, price, lots| {
                id += 1;
                b.submit_limit(id, owner, side, price, lots, true, SimTime(0))
                    .unwrap();
            };
            add(&mut b, Owner::External, best, 1 + pick(3));
            let (mut visible, mut deepest) = (b.levels(side)[0].2, best);
            for k in 1..=x.window {
                match pick(4) {
                    0 => {
                        let n = 1 + pick(3);
                        add(&mut b, Owner::External, best + away * k, n);
                        visible += n;
                        deepest = best + away * k;
                    }
                    1 => add(&mut b, Owner::Own, best + away * k, 1 + pick(4)),
                    _ => {}
                }
            }
            let extra = 1 + pick(7);
            let q = visible + extra;
            let position = if long { q } else { -q };
            assert!(exit_value(&b, &c, &fees, position).is_err());
            let r = exit_range(&b, &c, &fees, position, &x).unwrap();
            assert_eq!(r.extrapolated_lots, extra);
            let start = best + away * (x.window + 1);
            assert!((deepest - best).abs() <= x.window);
            // The curve itself: the worst book the assumption allows.
            let mut curve = b.clone();
            let mut open = b.clone();
            for j in 1..=extra {
                add(
                    &mut curve,
                    Owner::External,
                    start + away * x.offset(j).unwrap(),
                    1,
                );
                // Anywhere from one tick beyond the window to the curve.
                let off = pick(x.offset(j).unwrap() + 1);
                add(&mut open, Owner::External, start + away * off, 1);
            }
            // More liquidity than the assumption needs changes nothing worse.
            add(&mut open, Owner::External, start + away * 400, 9);
            let on_curve = exit_value(&curve, &c, &fees, position).unwrap();
            assert_eq!(on_curve, r.low, "case {case}");
            let real = exit_value(&open, &c, &fees, position).unwrap();
            assert!(
                r.low.net_atoms().unwrap() <= real.net_atoms().unwrap(),
                "case {case}"
            );
            assert!(
                real.net_atoms().unwrap() <= r.high.net_atoms().unwrap(),
                "case {case}"
            );
            strictly_inside += usize::from(
                r.low.net_atoms().unwrap() < real.net_atoms().unwrap()
                    && real.net_atoms().unwrap() < r.high.net_atoms().unwrap(),
            );
            // Never better than the mid of the visible touch, fee or not.
            let mid_value = c.notional(best, q).unwrap();
            if long {
                assert!(r.high.net_atoms().unwrap() < mid_value);
            } else {
                assert!(r.high.net_atoms().unwrap() < -mid_value);
            }
        }
        assert!(strictly_inside > 100, "{strictly_inside}");
    }

    #[test]
    fn funding_is_paid_by_longs_at_positive_rates() {
        let c = ContractSpec::usdc_linear();
        let mut a = Account::new(c.clone(), FeeRates::binance_usdc_perpetual(4_000), 0).unwrap();
        a.fill(Side::Bid, 100_000, 3, Liquidity::Maker).unwrap();
        let before = a.cash();
        let (delta, _) = a.funding("f1", 100_000, 1_000).unwrap();
        assert_eq!(
            delta,
            -rate_amount(c.notional(100_000, 3).unwrap(), 1_000, 6)
                .unwrap()
                .0
        );
        assert!(delta < 0);
        assert_eq!(a.cash(), before + delta);
        assert_eq!(a.funding_atoms, delta);
    }
}
