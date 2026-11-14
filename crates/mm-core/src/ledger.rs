//! Exact self-financing economic ledger, NOT the exchange wallet or margin balance.
use imbl::OrdMap;
use serde::{Deserialize, Serialize};
use trading_types::Result;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trade {
    pub symbol: String,
    pub id: u64,
    pub side: i64,
    pub quantity: i64,
    pub price: i64,
    /// Fee in money atoms: positive a cost, negative a rebate; `None` unknown.
    pub fee: Option<i128>,
    /// The fee as the venue reported it minus `fee`, exactly, in `10^-18`
    /// money units, when the venue reports more decimals than the money
    /// unit (`trading_types::rounded_atoms`). Cash is booked in whole atoms;
    /// reconciliation subtracts the accumulated residual so the comparison
    /// stays exact. Left out when zero.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub fee_residual: i128,
}
pub(crate) fn is_zero(v: &i128) -> bool {
    *v == 0
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "LedgerWire")]
pub struct Ledger {
    pub symbol: String,
    pub position: i64,
    pub cash_product_atoms: i128,
    notional_multiplier: i128,
    trades: OrdMap<u64, Trade>,
    cash_events: OrdMap<String, i128>,
    /// For each cash event reported finer than the money unit: the reported
    /// amount minus the booked `cash_events` atoms, exactly, in `10^-18`
    /// money units. Left out when empty.
    #[serde(default, skip_serializing_if = "OrdMap::is_empty")]
    cash_residuals: OrdMap<String, i128>,
    /// The cash events that are capital, not trading income: transfers in
    /// and out, conversions, bonuses. They move the cash (the wallet is
    /// compared with it) but are no gain or loss of the strategy, so
    /// `trading_wealth` leaves them out. Left out when empty.
    #[serde(default, skip_serializing_if = "imbl::OrdSet::is_empty")]
    capital_events: imbl::OrdSet<String>,
    /// Number of recorded trades whose fee is still unknown; kept in step with `trades`
    /// so that `missing_fees` does not scan the whole trade history. Derived data:
    /// never serialized, recounted from `trades` on deserialization.
    #[serde(skip)]
    missing_fee_count: usize,
    /// Sum of `fee_residual` over the recorded trades whose fee is known;
    /// derived like `missing_fee_count`, recounted on deserialization.
    #[serde(skip)]
    fee_residual_total: i128,
    /// Sum of `cash_residuals`; derived, recounted on deserialization.
    #[serde(skip)]
    cash_residual_total: i128,
    /// Sum of the booked atoms of `capital_events`; derived.
    #[serde(skip)]
    capital_total: i128,
    /// Sum of the residuals of `capital_events`; derived.
    #[serde(skip)]
    capital_residual_total: i128,
}
#[derive(Deserialize)]
struct LedgerWire {
    symbol: String,
    position: i64,
    cash_product_atoms: i128,
    notional_multiplier: i128,
    trades: OrdMap<u64, Trade>,
    cash_events: OrdMap<String, i128>,
    #[serde(default)]
    cash_residuals: OrdMap<String, i128>,
    #[serde(default)]
    capital_events: imbl::OrdSet<String>,
}
impl From<LedgerWire> for Ledger {
    fn from(w: LedgerWire) -> Self {
        let missing_fee_count = w.trades.values().filter(|t| t.fee.is_none()).count();
        // A sum that overflows cannot come from trades this ledger accepted.
        let fee_residual_total = w
            .trades
            .values()
            .filter(|t| t.fee.is_some())
            .fold(0i128, |a, t| a.saturating_add(t.fee_residual));
        let cash_residual_total = w
            .cash_residuals
            .values()
            .fold(0i128, |a, r| a.saturating_add(*r));
        let capital_total = w
            .capital_events
            .iter()
            .filter_map(|id| w.cash_events.get(id))
            .fold(0i128, |a, d| a.saturating_add(*d));
        let capital_residual_total = w
            .capital_events
            .iter()
            .filter_map(|id| w.cash_residuals.get(id))
            .fold(0i128, |a, r| a.saturating_add(*r));
        Self {
            symbol: w.symbol,
            position: w.position,
            cash_product_atoms: w.cash_product_atoms,
            notional_multiplier: w.notional_multiplier,
            trades: w.trades,
            cash_events: w.cash_events,
            cash_residuals: w.cash_residuals,
            capital_events: w.capital_events,
            missing_fee_count,
            fee_residual_total,
            cash_residual_total,
            capital_total,
            capital_residual_total,
        }
    }
}
impl Ledger {
    pub fn new(symbol: String, cash: i128) -> Self {
        Self {
            symbol,
            position: 0,
            cash_product_atoms: cash,
            notional_multiplier: 1,
            trades: OrdMap::new(),
            cash_events: OrdMap::new(),
            cash_residuals: OrdMap::new(),
            capital_events: imbl::OrdSet::new(),
            missing_fee_count: 0,
            fee_residual_total: 0,
            cash_residual_total: 0,
            capital_total: 0,
            capital_residual_total: 0,
        }
    }
    /// Construct an exact ledger whose cash and fees use the declared money scale.
    /// The legacy field name cash_product_atoms is retained for WAL schema continuity.
    pub fn with_money_scale(
        symbol: String,
        cash: i128,
        units: &trading_types::Units,
        money_scale: u8,
    ) -> Result<Self> {
        units.validate()?;
        let product_scale = units
            .price_decimals
            .checked_add(units.quantity_decimals)
            .ok_or("scale overflow")?;
        if money_scale > 18 || money_scale < product_scale {
            return Err("money scale cannot exactly represent notionals".into());
        }
        let mut ledger = Self::new(symbol, cash);
        ledger.notional_multiplier = 10_i128.pow(u32::from(money_scale - product_scale));
        Ok(ledger)
    }
    /// Exact linear contract multiplier, expressed in this ledger's money atoms.
    pub fn with_contract(contract: &crate::contracts::Contract, cash: i128) -> Result<Self> {
        contract.validate()?;
        let mut ledger = Self::new(contract.identity.instrument.clone(), cash);
        ledger.notional_multiplier = contract.notional_multiplier()?;
        Ok(ledger)
    }
    /// Recorded trades, by trade id.
    pub fn trades(&self) -> impl Iterator<Item = &Trade> {
        self.trades.values()
    }
    pub fn trade_count(&self) -> usize {
        self.trades.len()
    }
    /// Lite first, full later: position is updated once and the fee is filled in once.
    pub fn trade(&mut self, t: Trade) -> Result<i64> {
        if t.symbol != self.symbol || ![-1, 1].contains(&t.side) || t.quantity <= 0 || t.price <= 0
        {
            return Err("invalid trade".into());
        }
        if t.fee.is_none() && t.fee_residual != 0 {
            return Err("fee residual without a fee".into());
        }
        if let Some(old) = self.trades.get(&t.id) {
            if old.side != t.side || old.quantity != t.quantity || old.price != t.price {
                return Err("conflicting trade ID".into());
            }
            if let (Some(a), Some(b)) = (old.fee, t.fee)
                && (a != b || old.fee_residual != t.fee_residual)
            {
                return Err("conflicting fee".into());
            }
            if old.fee.is_none()
                && let Some(fee) = t.fee
            {
                let cash = self
                    .cash_product_atoms
                    .checked_sub(fee)
                    .ok_or("fee overflow")?;
                let missing = self
                    .missing_fee_count
                    .checked_sub(1)
                    .ok_or("missing-fee count out of sync")?;
                let residual = self
                    .fee_residual_total
                    .checked_add(t.fee_residual)
                    .ok_or("fee residual overflow")?;
                self.cash_product_atoms = cash;
                self.missing_fee_count = missing;
                self.fee_residual_total = residual;
                self.trades.insert(t.id, t);
            }
            return Ok(0);
        }
        let missing = self
            .missing_fee_count
            .checked_add(usize::from(t.fee.is_none()))
            .ok_or("missing-fee count overflow")?;
        let signed = t.quantity.checked_mul(t.side).ok_or("quantity overflow")?;
        let position = self
            .position
            .checked_add(signed)
            .ok_or("position overflow")?;
        let flow = i128::from(signed)
            .checked_mul(i128::from(t.price))
            .and_then(|x| x.checked_mul(self.notional_multiplier))
            .ok_or("notional overflow")?;
        let cash = self
            .cash_product_atoms
            .checked_sub(flow)
            .and_then(|v| v.checked_sub(t.fee.unwrap_or(0)))
            .ok_or("cash overflow")?;
        let residual = self
            .fee_residual_total
            .checked_add(t.fee_residual)
            .ok_or("fee residual overflow")?;
        self.position = position;
        self.cash_product_atoms = cash;
        self.missing_fee_count = missing;
        self.fee_residual_total = residual;
        self.trades.insert(t.id, t);
        Ok(signed)
    }
    /// Books `delta` money atoms once per `id` as trading income or cost
    /// (funding, rebates): `cash_flow` with `capital` false.
    pub fn cash_event(&mut self, id: String, delta: i128, residual: i128) -> Result<()> {
        self.cash_flow(id, delta, residual, false)
    }
    /// Books `delta` money atoms once per `id`. `residual` is the reported
    /// amount minus `delta`, exactly, in `10^-18` money units (non-zero only
    /// when the venue reports more decimals than the money unit); it is kept
    /// so reconciliation compares the exact cash (`fee_residual`). `capital`
    /// marks a transfer, conversion or bonus: it moves the cash like any
    /// other event but is left out of `trading_wealth`. The same id with
    /// another delta, residual or class is a conflict.
    pub fn cash_flow(
        &mut self,
        id: String,
        delta: i128,
        residual: i128,
        capital: bool,
    ) -> Result<()> {
        if id.is_empty() {
            return Err("empty cash event ID".into());
        }
        if let Some(old) = self.cash_events.get(&id) {
            let old_residual = self.cash_residuals.get(&id).copied().unwrap_or(0);
            return if *old == delta
                && old_residual == residual
                && self.capital_events.contains(&id) == capital
            {
                Ok(())
            } else {
                Err("cash event ID conflict".into())
            };
        }
        let cash = self
            .cash_product_atoms
            .checked_add(delta)
            .ok_or("cash overflow")?;
        let total = self
            .cash_residual_total
            .checked_add(residual)
            .ok_or("cash residual overflow")?;
        let (capital_total, capital_residual_total) = if capital {
            (
                self.capital_total
                    .checked_add(delta)
                    .ok_or("capital flow overflow")?,
                self.capital_residual_total
                    .checked_add(residual)
                    .ok_or("capital flow overflow")?,
            )
        } else {
            (self.capital_total, self.capital_residual_total)
        };
        self.cash_product_atoms = cash;
        self.cash_residual_total = total;
        self.capital_total = capital_total;
        self.capital_residual_total = capital_residual_total;
        if residual != 0 {
            self.cash_residuals.insert(id.clone(), residual);
        }
        if capital {
            self.capital_events.insert(id.clone());
        }
        self.cash_events.insert(id, delta);
        Ok(())
    }
    /// Net capital booked so far (transfers in less transfers out,
    /// conversions, bonuses), in money atoms as booked.
    pub fn capital_flow(&self) -> i128 {
        self.capital_total
    }
    pub fn wealth(&self, price: i64) -> Result<i128> {
        if price <= 0 {
            return Err("invalid mark".into());
        }
        let marked = i128::from(self.position)
            .checked_mul(i128::from(price))
            .and_then(|x| x.checked_mul(self.notional_multiplier))
            .ok_or("mark overflow")?;
        self.cash_product_atoms
            .checked_add(marked)
            .ok_or("wealth overflow".into())
    }
    /// Cash for risk and P&L: the exact cash (booked atoms minus the
    /// accumulated rounding residual, `fee_residual`), rounded down to a
    /// money atom of `money_decimals`. Never above the exact cash and less
    /// than one atom below it, however many rounded fees and cash events
    /// were booked; the booked `cash_product_atoms` may be off by up to half
    /// an atom per booking, and in one direction when a fixed fee rate
    /// rounds the same way every time.
    pub fn risk_cash(&self, money_decimals: u8) -> Result<i128> {
        let scale = trading_types::RESIDUAL_DECIMALS
            .checked_sub(money_decimals)
            .ok_or("money unit finer than the residual unit")?;
        let factor = 10i128.pow(u32::from(scale));
        self.cash_product_atoms
            .checked_mul(factor)
            .and_then(|c| c.checked_sub(self.fee_residual()))
            .map(|exact| exact.div_euclid(factor))
            .ok_or_else(|| "exact cash overflow".into())
    }
    /// Marked wealth on `risk_cash`: what loss limits, consumed loss and
    /// the marked-wealth readout use.
    pub fn risk_wealth(&self, price: i64, money_decimals: u8) -> Result<i128> {
        let booked = self.wealth(price)?;
        booked
            .checked_sub(self.cash_product_atoms)
            .and_then(|marked| marked.checked_add(self.risk_cash(money_decimals).ok()?))
            .ok_or_else(|| "wealth overflow".into())
    }
    /// Marked wealth net of capital flows: `risk_wealth` less the exact
    /// net capital booked (`cash_flow` with `capital`), rounded down to a
    /// money atom. This is the wealth the risk mandate's loss limit and
    /// protected floor are measured on: a deposit does not widen them and a
    /// withdrawal is not a loss. Never above the exact value.
    pub fn trading_wealth(&self, price: i64, money_decimals: u8) -> Result<i128> {
        let scale = trading_types::RESIDUAL_DECIMALS
            .checked_sub(money_decimals)
            .ok_or("money unit finer than the residual unit")?;
        let factor = 10i128.pow(u32::from(scale));
        let marked = self
            .wealth(price)?
            .checked_sub(self.cash_product_atoms)
            .ok_or("wealth overflow")?;
        // Exact trading cash, in 10^-18 units: booked cash less the
        // accumulated residual, less the exact capital (booked plus its
        // residual).
        let trading_cash = self
            .cash_product_atoms
            .checked_sub(self.capital_total)
            .and_then(|c| c.checked_mul(factor))
            .and_then(|c| c.checked_sub(self.fee_residual()))
            .and_then(|c| c.checked_sub(self.capital_residual_total))
            .map(|exact| exact.div_euclid(factor))
            .ok_or("exact cash overflow")?;
        trading_cash
            .checked_add(marked)
            .ok_or_else(|| "wealth overflow".into())
    }
    pub fn missing_fees(&self) -> usize {
        self.missing_fee_count
    }
    /// Accumulated rounding residual, in `10^-18` money units: the exact
    /// cash is `cash_product_atoms` (in money atoms) minus this. It is the
    /// sum of `Trade::fee_residual` (a fee is a cost) less the cash events'
    /// residuals (a cash event is a credit). Saturates; a sum that large
    /// cannot agree with any account.
    pub fn fee_residual(&self) -> i128 {
        self.fee_residual_total
            .saturating_sub(self.cash_residual_total)
    }
}

#[cfg(test)]
mod cash_residual_tests {
    use super::*;

    /// Review 6 (fee rounding): a fixed maker rebate of -0.0000914 rounds
    /// to -0.0001 at 4 decimals on every fill, so the booked cash overstates
    /// the rebate by 0.0000086 a fill, always the same way. Risk cash stays
    /// within one atom of the exact cash whatever the number of fills.
    #[test]
    fn risk_cash_follows_the_exact_cash_not_the_rounded_bookings() {
        let mut ledger = Ledger::new("BTCUSDC".into(), 10_000_000);
        // Reported -0.0000914 = booked -1 atom + residual 0.0000086
        // (in 1e-18 units: 86 * 10^11).
        let residual = 86 * 10i128.pow(11);
        for fill in 0..1_000u64 {
            ledger
                .trade(Trade {
                    symbol: "BTCUSDC".into(),
                    id: fill,
                    side: if fill % 2 == 0 { 1 } else { -1 },
                    quantity: 1,
                    price: 100,
                    fee: Some(-1),
                    fee_residual: residual,
                })
                .unwrap();
        }
        // 500 buys and 500 sells at one price: flat, trade cash nets to 0.
        assert_eq!(ledger.position, 0);
        // Booked: 1000 rebates of 1 atom. Exact: 1000 x 0.914 = 914 atoms.
        assert_eq!(ledger.cash_product_atoms, 10_000_000 + 1_000);
        assert_eq!(ledger.risk_cash(4).unwrap(), 10_000_000 + 914);
        assert_eq!(ledger.risk_wealth(100, 4).unwrap(), 10_000_000 + 914);
        assert_eq!(ledger.wealth(100).unwrap(), 10_000_000 + 1_000);
        // A fractional exact cash rounds down: never above the exact value.
        let mut one = Ledger::new("BTCUSDC".into(), 0);
        one.cash_event("rebate".into(), 1, 4 * 10i128.pow(13))
            .unwrap();
        // Reported 0.00014: booked 1, exact 1.4 atoms; risk cash 1.
        assert_eq!(one.risk_cash(4).unwrap(), 1);
        let mut cost = Ledger::new("BTCUSDC".into(), 0);
        cost.cash_event("funding".into(), -1, 4 * 10i128.pow(13))
            .unwrap();
        // Reported -0.00006: booked -1, exact -0.6 atoms; risk cash -1.
        assert_eq!(cost.risk_cash(4).unwrap(), -1);
    }

    #[test]
    fn a_cash_event_finer_than_the_money_unit_keeps_its_exact_residual() {
        let mut ledger = Ledger::new("BTCUSDC".into(), 1_000);
        // 0.00012345 at 4 decimals: 1 atom booked, 0.2345 atom (in 1e-18
        // units) kept; exact cash = booked + residual.
        let residual = 2_345 * 10i128.pow(10);
        ledger.cash_event("rebate".into(), 1, residual).unwrap();
        assert_eq!(ledger.cash_product_atoms, 1_001);
        assert_eq!(ledger.fee_residual(), -residual);
        // Applied again: once. Another residual for the same id: conflict.
        ledger.cash_event("rebate".into(), 1, residual).unwrap();
        assert_eq!(ledger.cash_product_atoms, 1_001);
        assert!(ledger.cash_event("rebate".into(), 1, 0).is_err());
        // Survives a round trip (recounted on deserialization).
        let back: Ledger = serde_json::from_str(&serde_json::to_string(&ledger).unwrap()).unwrap();
        assert_eq!(back.fee_residual(), -residual);
        assert_eq!(back, ledger);
        // Without a residual nothing new is serialized.
        let mut plain = Ledger::new("BTCUSDC".into(), 1_000);
        plain.cash_event("funding".into(), -3, 0).unwrap();
        assert!(
            !serde_json::to_string(&plain)
                .unwrap()
                .contains("cash_residuals")
        );
    }
}
