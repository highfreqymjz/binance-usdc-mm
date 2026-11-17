//! Exact self-financing economic ledger, NOT the exchange wallet or margin balance.
use crate::Result;
use imbl::OrdMap;
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trade {
    pub symbol: String,
    pub id: u64,
    pub side: i64,
    pub quantity: i64,
    pub price: i64,
    /// Fee in money atoms: positive a cost, negative a rebate; `None` unknown.
    #[serde(deserialize_with = "required_fee")]
    pub fee: Option<i128>,
    /// The fee as the venue reported it minus `fee`, exactly, in `10^-18`
    /// money units, when the venue reports more decimals than the money
    /// unit (`crate::rounded_atoms`). Cash is booked in whole atoms;
    /// reconciliation subtracts the accumulated residual so the comparison
    /// stays exact. Always present in the current serialized trade.
    pub fee_residual: i128,
}
fn required_fee<'de, D>(deserializer: D) -> std::result::Result<Option<i128>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<i128>::deserialize(deserializer)
}
pub(crate) fn is_zero(v: &i128) -> bool {
    *v == 0
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "LedgerWire")]
pub struct Ledger {
    pub symbol: String,
    pub position: i64,
    pub cash_product_atoms: i128,
    notional_multiplier: i128,
    trades: OrdMap<u64, Trade>,
    cash_events: OrdMap<String, i128>,
    /// For each cash event reported finer than the money unit: the reported
    /// amount minus the booked `cash_events` atoms, exactly, in `10^-18`
    /// money units. Individual zero residuals are not stored; the map itself
    /// is always present in the current serialized ledger.
    cash_residuals: OrdMap<String, i128>,
    /// The cash events that are capital, not trading income: transfers in
    /// and out, conversions, bonuses. They move the cash (the wallet is
    /// compared with it) but are no gain or loss of the strategy, so
    /// `trading_wealth` leaves them out. The set is always serialized, even when empty.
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
#[serde(deny_unknown_fields)]
struct LedgerWire {
    symbol: String,
    position: i64,
    cash_product_atoms: i128,
    notional_multiplier: i128,
    trades: OrdMap<u64, Trade>,
    cash_events: OrdMap<String, i128>,
    cash_residuals: OrdMap<String, i128>,
    capital_events: imbl::OrdSet<String>,
}
/// Sum unordered checkpoint entries without making their key ordering an
/// economic constraint. Consume an opposite-sign item when possible; only
/// when one sign is exhausted can checked_add overflow, in which case the
/// exact total itself lies outside i128. A sorted prefix may overflow even
/// though the original chronological bookings and final sum were valid.
fn checked_unordered_sum(
    values: impl Iterator<Item = i128> + Clone,
    overflow: &str,
) -> Result<i128> {
    let mut positive = values.clone().filter(|v| *v > 0);
    let mut negative = values.filter(|v| *v < 0);
    let mut total = 0i128;
    loop {
        let value = if total >= 0 {
            negative.next().or_else(|| positive.next())
        } else {
            positive.next().or_else(|| negative.next())
        };
        let Some(value) = value else { return Ok(total) };
        total = total.checked_add(value).ok_or(overflow)?;
    }
}
impl TryFrom<LedgerWire> for Ledger {
    type Error = String;
    fn try_from(w: LedgerWire) -> Result<Self> {
        if w.notional_multiplier <= 0 {
            return Err("invalid ledger notional multiplier".into());
        }
        for (id, trade) in &w.trades {
            if *id != trade.id
                || trade.symbol != w.symbol
                || ![-1, 1].contains(&trade.side)
                || trade.quantity <= 0
                || trade.price <= 0
                || (trade.fee.is_none() && trade.fee_residual != 0)
            {
                return Err("invalid recovered ledger trade identity or amount".into());
            }
        }
        if w.cash_events.keys().any(String::is_empty)
            || w.cash_residuals
                .keys()
                .any(|id| !w.cash_events.contains_key(id))
            || w.capital_events
                .iter()
                .any(|id| !w.cash_events.contains_key(id))
        {
            return Err("recovered ledger cash metadata lacks its event".into());
        }
        let missing_fee_count = w.trades.values().filter(|t| t.fee.is_none()).count();
        let fee_residual_total = checked_unordered_sum(
            w.trades
                .iter()
                .filter(|(_, t)| t.fee.is_some())
                .map(|(_, t)| t.fee_residual),
            "recovered ledger fee residual overflow",
        )?;
        let cash_residual_total = checked_unordered_sum(
            w.cash_residuals.iter().map(|(_, value)| *value),
            "recovered ledger cash residual overflow",
        )?;
        let capital_total = checked_unordered_sum(
            w.capital_events.iter().map(|id| w.cash_events[id]),
            "recovered ledger capital flow overflow",
        )?;
        let capital_residual_total = checked_unordered_sum(
            w.capital_events
                .iter()
                .filter_map(|id| w.cash_residuals.get(id).copied()),
            "recovered ledger capital residual overflow",
        )?;
        fee_residual_total
            .checked_sub(cash_residual_total)
            .ok_or("recovered ledger net residual overflow")?;
        Ok(Self {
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
        })
    }
}
impl Ledger {
    /// Number of own trades the ledger has booked (each own fill is one).
    pub fn trade_count(&self) -> usize {
        self.trades.len()
    }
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
    /// Cash and fees use money atoms; notionals use the exact scale multiplier.
    pub fn with_money_scale(
        symbol: String,
        cash: i128,
        units: &crate::CoreUnits,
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
                residual
                    .checked_sub(self.cash_residual_total)
                    .ok_or("net residual overflow")?;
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
        residual
            .checked_sub(self.cash_residual_total)
            .ok_or("net residual overflow")?;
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
        self.fee_residual_total
            .checked_sub(total)
            .ok_or("net residual overflow")?;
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
        let scale = crate::RESIDUAL_DECIMALS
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
        let scale = crate::RESIDUAL_DECIMALS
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
    /// Authoritative identity used by downstream evidence; repeated private
    /// and REST reports must not create another fill or restart its clock.
    pub fn recorded_trade(&self, id: u64) -> Option<&Trade> {
        self.trades.get(&id)
    }
    /// Exact booked cash identity, including zero-value events. In the
    /// current sparse maps, absent event metadata means zero/non-capital.
    pub fn recorded_cash(&self, id: &str) -> Option<(i128, i128, bool)> {
        self.cash_events.get(id).map(|delta| {
            (
                *delta,
                self.cash_residuals.get(id).copied().unwrap_or(0),
                self.capital_events.contains(id),
            )
        })
    }
    /// Accumulated rounding residual, in `10^-18` money units: the exact
    /// cash is `cash_product_atoms` (in money atoms) minus this. It is the
    /// sum of `Trade::fee_residual` (a fee is a cost) less the cash events'
    /// residuals (a cash event is a credit). Bookings and deserialization
    /// check this difference before installing either private cache.
    pub fn fee_residual(&self) -> i128 {
        self.fee_residual_total - self.cash_residual_total
    }
}

#[cfg(test)]
mod cash_residual_tests {
    use super::*;

    fn recovered(ledger: &Ledger) -> Result<Ledger> {
        serde_json::from_str(&serde_json::to_string(ledger).unwrap()).map_err(|e| e.to_string())
    }
    fn recovery_trade(id: u64, residual: i128) -> Trade {
        Trade {
            symbol: "BTCUSDC".into(),
            id,
            side: 1,
            quantity: 1,
            price: 1,
            fee: Some(0),
            fee_residual: residual,
        }
    }
    #[test]
    fn recovered_cache_overflow_and_orphan_metadata_are_rejected() {
        let base = Ledger::new("BTCUSDC".into(), 0);
        let mut fees = base.clone();
        fees.trades.insert(1, recovery_trade(1, i128::MAX));
        fees.trades.insert(2, recovery_trade(2, 1));
        assert!(
            recovered(&fees)
                .unwrap_err()
                .contains("fee residual overflow")
        );

        let mut cash = base.clone();
        for (id, amount) in [("a", i128::MAX), ("b", 1)] {
            cash.cash_events.insert(id.into(), 0);
            cash.cash_residuals.insert(id.into(), amount);
        }
        assert!(
            recovered(&cash)
                .unwrap_err()
                .contains("cash residual overflow")
        );

        let mut capital = base.clone();
        for (id, amount) in [("a", i128::MAX), ("b", 1)] {
            capital.cash_events.insert(id.into(), amount);
            capital.capital_events.insert(id.into());
        }
        assert!(
            recovered(&capital)
                .unwrap_err()
                .contains("capital flow overflow")
        );

        // Total cash residual is representable, but its capital subset is not.
        let mut capital_residual = base.clone();
        for (id, amount, is_capital) in [("a", i128::MAX, true), ("b", 1, true), ("c", -1, false)] {
            capital_residual.cash_events.insert(id.into(), 0);
            capital_residual.cash_residuals.insert(id.into(), amount);
            if is_capital {
                capital_residual.capital_events.insert(id.into());
            }
        }
        assert!(
            recovered(&capital_residual)
                .unwrap_err()
                .contains("capital residual overflow")
        );

        let mut orphan = base.clone();
        orphan.capital_events.insert("missing".into());
        assert!(recovered(&orphan).is_err());
        let mut wrong_id = base;
        wrong_id.trades.insert(1, recovery_trade(2, 0));
        assert!(recovered(&wrong_id).is_err());
    }
    #[test]
    fn valid_cache_totals_survive_different_chronological_and_key_orders() {
        let mut ledger = Ledger::new("BTCUSDC".into(), 0);
        // Chronological sums remain representable; sorted keys a,b,c have
        // an overflowing prefix and must not change the recovered total.
        ledger.cash_flow("a".into(), i128::MAX, 0, true).unwrap();
        ledger.cash_flow("c".into(), -i128::MAX, 0, true).unwrap();
        ledger.cash_flow("b".into(), i128::MAX, 0, true).unwrap();
        assert_eq!(recovered(&ledger).unwrap(), ledger);
        assert_eq!(
            checked_unordered_sum([i128::MIN, i128::MAX, 1].into_iter(), "overflow").unwrap(),
            0
        );
        assert!(checked_unordered_sum([i128::MIN, -1].into_iter(), "overflow").is_err());
        assert!(checked_unordered_sum([i128::MAX, 1].into_iter(), "overflow").is_err());
    }
    #[test]
    fn net_residual_overflow_rejects_bookings_without_mutation() {
        let mut ledger = Ledger::new("BTCUSDC".into(), 100);
        ledger.trade(recovery_trade(1, i128::MAX)).unwrap();
        let before = ledger.clone();
        assert!(ledger.cash_event("bad".into(), 0, -1).is_err());
        assert_eq!(ledger, before);
        let mut wire = before.clone();
        wire.cash_events.insert("bad".into(), 0);
        wire.cash_residuals.insert("bad".into(), -1);
        assert!(
            recovered(&wire)
                .unwrap_err()
                .contains("net residual overflow")
        );

        let mut ledger = Ledger::new("BTCUSDC".into(), 100);
        ledger.cash_event("credit".into(), 0, -1).unwrap();
        let before = ledger.clone();
        assert!(ledger.trade(recovery_trade(1, i128::MAX)).is_err());
        assert_eq!(ledger, before);
        let mut unknown = recovery_trade(1, 0);
        unknown.fee = None;
        ledger.trade(unknown).unwrap();
        let before = ledger.clone();
        assert!(ledger.trade(recovery_trade(1, i128::MAX)).is_err());
        assert_eq!(ledger, before);
    }
    #[test]
    fn recorded_cash_preserves_zero_and_sparse_metadata() {
        let mut ledger = Ledger::new("BTCUSDC".into(), 100);
        assert_eq!(ledger.recorded_cash("absent"), None);
        ledger.cash_flow("zero".into(), 0, 0, false).unwrap();
        ledger.cash_flow("capital".into(), 7, -2, true).unwrap();
        assert_eq!(ledger.recorded_cash("zero"), Some((0, 0, false)));
        assert_eq!(ledger.recorded_cash("capital"), Some((7, -2, true)));
        let recovered = recovered(&ledger).unwrap();
        assert_eq!(recovered.recorded_cash("zero"), Some((0, 0, false)));
        assert_eq!(recovered.recorded_cash("capital"), Some((7, -2, true)));
    }
    #[test]
    fn current_wire_rejects_missing_economic_fields_and_unknown_metadata() {
        let mut ledger = Ledger::new("BTCUSDC".into(), 100);
        ledger.trade(recovery_trade(1, 0)).unwrap();
        let wire = serde_json::to_value(&ledger).unwrap();
        for field in ["cash_residuals", "capital_events"] {
            let mut incomplete = wire.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(serde_json::from_value::<Ledger>(incomplete).is_err());
        }
        for field in ["fee", "fee_residual"] {
            let mut incomplete = wire.clone();
            incomplete["trades"]["1"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(serde_json::from_value::<Ledger>(incomplete).is_err());
        }
        let mut unexpected = wire;
        unexpected["obsolete_cache"] = serde_json::json!(0);
        assert!(serde_json::from_value::<Ledger>(unexpected).is_err());
    }
    #[test]
    fn current_wire_and_late_fee_keep_the_same_ledger() {
        let mut ledger = Ledger::new("BTCUSDC".into(), 100);
        let mut trade = recovery_trade(1, 0);
        trade.fee = None;
        ledger.trade(trade.clone()).unwrap();
        let wire = serde_json::to_string(&ledger).unwrap();
        assert!(wire.contains("\"cash_residuals\":{}"));
        assert!(wire.contains("\"capital_events\":[]"));
        assert!(!wire.contains("missing_fee_count"));
        let mut restored = recovered(&ledger).unwrap();
        assert_eq!(restored.missing_fees(), 1);
        trade.fee = Some(3);
        assert_eq!(restored.trade(trade.clone()).unwrap(), 0);
        assert_eq!(restored.trade(trade).unwrap(), 0);
        assert_eq!(restored.position, 1);
        assert_eq!(restored.cash_product_atoms, 96);
        assert_eq!(restored.missing_fees(), 0);
        assert_eq!(recovered(&restored).unwrap(), restored);
    }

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
        // The current strict schema always serializes the residual map, even
        // when it is empty.
        let mut plain = Ledger::new("BTCUSDC".into(), 1_000);
        plain.cash_event("funding".into(), -3, 0).unwrap();
        assert!(
            serde_json::to_string(&plain)
                .unwrap()
                .contains("\"cash_residuals\":{}")
        );
    }
}
