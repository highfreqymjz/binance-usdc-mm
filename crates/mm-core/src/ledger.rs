//! Exact self-financing economic ledger, NOT the exchange wallet or margin balance.
pub(crate) mod cold;
use cold::Index;
use crate::Result;
use imbl::OrdMap;
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Trade {
    pub symbol: String,
    pub id: u64,
    /// Venue's unscoped execution sequence. The ledger's key is still the
    /// account-scoped identity above.
    #[serde(deserialize_with = "required_option")]
    pub native_trade_id: Option<u64>,
    /// Managed order identified by the canonical fill evidence.
    #[serde(deserialize_with = "required_option")]
    pub managed_order_id: Option<u64>,
    /// Local order generation when private fill evidence identifies it.
    /// The trade identity and booked cash remain authoritative before this
    /// optional attribution arrives, and a later report can complete it.
    #[serde(deserialize_with = "Option::deserialize")]
    pub managed_order_generation: Option<u64>,
    pub forced_close_reason: Option<String>,
    pub side: i64,
    pub quantity: i64,
    pub price: i64,
    /// Exchange-reported liquidity side. Maker status alone does not identify the counterparty.
    pub maker: Option<bool>,
    /// Exchange execution clock in Unix milliseconds.
    pub execution_ms: Option<u64>,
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
impl Trade {
    fn validate_booking(&self, symbol: &str) -> Result<()> {
        if self.symbol != symbol || ![-1, 1].contains(&self.side) || self.quantity <= 0 || self.price <= 0
        {
            return Err("invalid trade".into());
        }
        if self.fee.is_none() && self.fee_residual != 0 {
            return Err("fee residual without a fee".into());
        }
        if self.forced_close_reason.as_deref().is_some_and(|reason| {
            self.managed_order_id.is_some()
                || !matches!(reason, "liquidation_execution" | "adl_execution" | "settlement_execution")
        }) {
            return Err("invalid forced trade attribution".into());
        }
        if self.managed_order_generation.is_some() && self.managed_order_id.is_none() {
            return Err("trade generation lacks its managed order identity".into());
        }
        Ok(())
    }

    fn signed_notional(&self, multiplier: i128) -> Result<i128> {
        (i128::from(self.quantity) * i128::from(self.side))
            .checked_mul(i128::from(self.price))
            .and_then(|x| x.checked_mul(multiplier))
            .ok_or_else(|| "notional overflow".into())
    }

    fn complete(&self) -> bool {
        self.native_trade_id.is_some() && self.managed_order_id.is_some() && self.maker.is_some()
            && self.execution_ms.is_some() && self.fee.is_some()
    }
}

fn required_fee<'de, D>(deserializer: D) -> std::result::Result<Option<i128>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Option::<i128>::deserialize(deserializer)
}

fn required_option<'de, D, T>(deserializer: D) -> std::result::Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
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
    #[serde(default, skip_serializing_if = "Index::is_empty")]
    pub(crate) archived_trades: Index<u64, Trade>,
    #[serde(skip)]
    opening_cash: i128,
    #[serde(skip)]
    complete_trades: imbl::OrdSet<u64>,
    /// All booked executions, irrespective of direction. Optional scheduling
    /// evidence only. Overflow disables it without invalidating cash.
    #[serde(skip)]
    gross_execution_atoms: Option<i128>,
    #[serde(default, skip_serializing_if = "Index::is_empty")]
    pub(crate) archived_cash: Index<String, (i128, i128, bool)>,
    #[serde(skip)]
    archived_capital_count: usize,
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
    /// `Ledger` omits an empty archive when it writes (`Index::is_empty`),
    /// so absence is the current format's encoding of "no archived record",
    /// not a legacy default. A present but corrupt index is still refused.
    #[serde(default)]
    archived_trades: Index<u64, Trade>,
    #[serde(default)]
    archived_cash: Index<String, (i128, i128, bool)>,
    cash_events: OrdMap<String, i128>,
    cash_residuals: OrdMap<String, i128>,
    capital_events: imbl::OrdSet<String>,
}
/// A sum of at most usize::MAX signed i128 records fits in two limbs.
/// Check its application range once all hot and archived records are included.
#[derive(Default)]
struct WideTotal { high: i128, low: u128 }

impl WideTotal {
    fn add(&mut self, value: i128) {
        let (low, carry) = self.low.overflowing_add(value as u128);
        self.low = low;
        self.high += i128::from(carry) - i128::from(value < 0);
    }

    fn subtract(&mut self, value: i128) {
        // Two's complement also handles i128::MIN.
        self.add(!value);
        self.add(1);
    }

    fn finish(self, reason: &str) -> Result<i128> {
        let value = self.low as i128;
        if self.high == (value >> 127) { Ok(value) } else { Err(reason.into()) }
    }
}

impl TryFrom<LedgerWire> for Ledger {
    type Error = String;
    fn try_from(w: LedgerWire) -> Result<Self> {
        if w.notional_multiplier <= 0 {
            return Err("invalid ledger notional multiplier".into());
        }
        let mut gross_execution_atoms = Some(0i128);
        let mut position = 0i128;
        let mut opening_cash = WideTotal::default();
        opening_cash.add(w.cash_product_atoms);
        let mut validate_trade = |id: &u64, trade: &Trade| -> Result<()> {
            if *id != trade.id {
                return Err("invalid recovered ledger trade identity".into());
            }
            trade.validate_booking(&w.symbol)?;
            let flow = trade.signed_notional(w.notional_multiplier)?;
            position = position.checked_add(i128::from(trade.side) * i128::from(trade.quantity))
                .ok_or("recovered ledger position overflow")?;
            opening_cash.add(flow);
            opening_cash.add(trade.fee.unwrap_or(0));
            gross_execution_atoms = gross_execution_atoms.and_then(|v| v.checked_add(flow.checked_abs()?));
            Ok(())
        };
        let mut fees = WideTotal::default();
        let mut complete_trades = imbl::OrdSet::new();
        for (id, trade) in &w.trades {
            validate_trade(id, trade)?;
            fees.add(trade.fee_residual);
            if trade.complete() { complete_trades.insert(*id); }
        }
        w.archived_trades.visit(|id, trade| {
            validate_trade(id, trade)?;
            if !trade.complete() || w.trades.contains_key(id) {
                return Err("incomplete or duplicate archived trade".into());
            }
            fees.add(trade.fee_residual);
            Ok(())
        })?;
        if position != i128::from(w.position) {
            return Err("recovered position disagrees with executions".into());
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
        let fee_residual_total = fees.finish("recovered ledger fee residual overflow")?;
        let mut cash_residual = WideTotal::default();
        let mut capital_cash = WideTotal::default();
        let mut capital_residual = WideTotal::default();
        let mut archived_capital_count = 0usize;
        w.archived_cash.visit(|id, &(delta, residual, capital)| {
            if id.is_empty() || w.cash_events.contains_key(id) {
                return Err("empty or duplicated archived cash identity".into());
            }
            opening_cash.subtract(delta);
            cash_residual.add(residual);
            if capital {
                archived_capital_count += 1;
                capital_cash.add(delta);
                capital_residual.add(residual);
            }
            Ok(())
        })?;
        for &delta in w.cash_events.values() { opening_cash.subtract(delta); }
        for residual in w.cash_residuals.values() { cash_residual.add(*residual); }
        for id in &w.capital_events {
            capital_cash.add(w.cash_events[id]);
            capital_residual.add(w.cash_residuals.get(id).copied().unwrap_or(0));
        }
        let cash_residual_total = cash_residual.finish("recovered ledger cash residual overflow")?;
        let capital_total = capital_cash.finish("recovered ledger capital flow overflow")?;
        let capital_residual_total = capital_residual.finish("recovered ledger capital residual overflow")?;
        fee_residual_total
            .checked_sub(cash_residual_total)
            .ok_or("recovered ledger net residual overflow")?;
        Ok(Self {
            opening_cash: opening_cash.finish("recovered opening cash overflow")?,
            symbol: w.symbol,
            position: w.position,
            cash_product_atoms: w.cash_product_atoms,
            notional_multiplier: w.notional_multiplier,
            trades: w.trades,
            archived_trades: w.archived_trades,
            complete_trades,
            gross_execution_atoms,
            archived_cash: w.archived_cash,
            archived_capital_count,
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
    // Engine ledgers start flat with zero cash. Standalone ledgers allow seed cash.
    pub(crate) fn validate_recovered_contract(&self, contract: &crate::contracts::Contract) -> Result<()> {
        if self.opening_cash != 0 || self.symbol != contract.identity.instrument
            || self.notional_multiplier != contract.notional_multiplier()?
        {
            return Err("recovered ledger disagrees with engine opening cash or contract".into());
        }
        Ok(())
    }


    /// Stream the disjoint live and archived execution sets of a verified checkpoint.
    /// Order is by storage, never by execution time.
    pub fn visit_executions(&self, mut visit: impl FnMut(&Trade) -> Result<()>) -> Result<()> {
        for trade in self.trades.values() {
            visit(trade)?;
        }
        self.archived_trades.visit(|_, trade| visit(trade))
    }

    /// Number of own trades the ledger has booked (each own fill is one).
    pub fn trade_count(&self) -> usize {
        self.trades.len() + self.archived_trades.len()
    }
    pub fn gross_execution_atoms(&self) -> Option<i128> {
        self.gross_execution_atoms
    }
    pub fn cash_event_count(&self) -> usize {
        self.cash_events.len() + self.archived_cash.len()
    }
    pub fn capital_event_count(&self) -> usize {
        self.capital_events.len() + self.archived_capital_count
    }
    pub fn new(symbol: String, cash: i128) -> Self {
        Self {
            symbol,
            opening_cash: cash,
            position: 0,
            cash_product_atoms: cash,
            notional_multiplier: 1,
            trades: OrdMap::new(),
            archived_trades: Index::default(),
            complete_trades: imbl::OrdSet::new(),
            gross_execution_atoms: Some(0),
            archived_cash: Index::default(),
            archived_capital_count: 0,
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
    /// Exact linear contract multiplier, expressed in this ledger's money atoms.
    pub fn with_contract(contract: &crate::contracts::Contract, cash: i128) -> Result<Self> {
        contract.validate()?;
        let mut ledger = Self::new(contract.identity.instrument.clone(), cash);
        ledger.notional_multiplier = contract.notional_multiplier()?;
        Ok(ledger)
    }
    /// Reports can complete missing metadata and fees without rebooking position.
    pub fn trade(&mut self, t: Trade) -> Result<i64> {
        t.validate_booking(&self.symbol)?;
        if let Some(old) = self.lookup_trade(t.id)? {
            if old.forced_close_reason != t.forced_close_reason {
                return Err("conflicting forced trade attribution".into());
            }
            if old.side != t.side || old.quantity != t.quantity || old.price != t.price {
                return Err("conflicting trade ID".into());
            }
            if matches!((old.maker, t.maker), (Some(a), Some(b)) if a != b) {
                return Err("conflicting trade liquidity side".into());
            }
            if matches!((old.execution_ms, t.execution_ms), (Some(a), Some(b)) if a != b) {
                return Err("conflicting trade execution time".into());
            }
            if matches!((old.native_trade_id, t.native_trade_id), (Some(a), Some(b)) if a != b) {
                return Err("conflicting native trade identity".into());
            }
            if matches!((old.managed_order_id, t.managed_order_id), (Some(a), Some(b)) if a != b) {
                return Err("conflicting managed trade order".into());
            }
            if matches!((old.managed_order_generation, t.managed_order_generation), (Some(a), Some(b)) if a != b) {
                return Err("conflicting managed trade generation".into());
            }
            if let (Some(a), Some(b)) = (old.fee, t.fee)
                && (a != b || old.fee_residual != t.fee_residual)
            {
                return Err("conflicting fee".into());
            }
            let mut merged = old.as_ref().clone();
            merged.maker = old.maker.or(t.maker);
            merged.execution_ms = old.execution_ms.or(t.execution_ms);
            merged.native_trade_id = old.native_trade_id.or(t.native_trade_id);
            merged.managed_order_id = old.managed_order_id.or(t.managed_order_id);
            merged.managed_order_generation = old.managed_order_generation.or(t.managed_order_generation);
            let changed = merged.maker != old.maker || merged.execution_ms != old.execution_ms
                || merged.native_trade_id != old.native_trade_id
                || merged.managed_order_id != old.managed_order_id
                || merged.managed_order_generation != old.managed_order_generation;
            if merged.fee.is_none()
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
                merged.fee = Some(fee);
                merged.fee_residual = t.fee_residual;
                self.store_existing_trade(merged)?;
            } else if changed {
                self.store_existing_trade(merged)?;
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
        let flow = t.signed_notional(self.notional_multiplier)?;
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
        self.gross_execution_atoms = self.gross_execution_atoms.and_then(|v| v.checked_add(flow.checked_abs()?));
        self.store_trade(t);
        Ok(signed)
    }
    #[cfg(test)]
    /// Books one physical trading cash settlement once per `id` as trading
    /// income or cost. Funding rows use their exchange transaction identity,
    /// so a public forecast never books cash and a repeated private row is an
    /// idempotent replay of the same settlement.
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
        if let Some(old) = self.lookup_cash(&id)? {
            return if old == (delta, residual, capital) { Ok(()) }
                else { Err("cash event ID conflict".into()) };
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
    pub(crate) fn marked_position(&self, price: i64) -> Result<i128> {
        if price <= 0 {
            return Err("invalid mark".into());
        }
        i128::from(self.position)
            .checked_mul(i128::from(price))
            .and_then(|x| x.checked_mul(self.notional_multiplier))
            .ok_or_else(|| "mark overflow".into())
    }
    /// Cash for risk and P&L: the exact cash (booked atoms minus the
    /// accumulated rounding residual, `fee_residual`), rounded down to a
    /// money atom of `money_decimals`. Never above the exact cash and less
    /// than one atom below it, however many rounded fees and cash events
    /// were booked; the booked `cash_product_atoms` may be off by up to half
    /// an atom per booking, and in one direction when a fixed fee rate
    /// rounds the same way every time.
    pub fn risk_cash(&self, money_decimals: u8) -> Result<i128> {
        let (exact, factor) = self.exact_cash_ratio(money_decimals)?;
        Ok(exact.div_euclid(factor))
    }

    /// Exact cash in money atoms as a numerator and positive denominator.
    pub fn exact_cash_ratio(&self, money_decimals: u8) -> Result<(i128, i128)> {
        let scale = crate::RESIDUAL_DECIMALS
            .checked_sub(money_decimals)
            .ok_or("money unit finer than the residual unit")?;
        let factor = 10i128.pow(u32::from(scale));
        let exact = self.cash_product_atoms
            .checked_mul(factor)
            .and_then(|c| c.checked_sub(self.fee_residual()))
            .ok_or("exact cash overflow")?;
        Ok((exact, factor))
    }
    /// Marked wealth on risk cash for the account readout.
    pub fn risk_wealth(&self, price: i64, money_decimals: u8) -> Result<i128> {
        self.marked_position(price)?
            .checked_add(self.risk_cash(money_decimals)?)
            .ok_or_else(|| "wealth overflow".into())
    }
    /// Marked wealth net of capital flows: `risk_wealth` less the exact
    /// net capital booked (`cash_flow` with `capital`), rounded down to a
    /// money atom. External capital flows are excluded from trading P&L.
    pub fn trading_wealth(&self, price: i64, money_decimals: u8) -> Result<i128> {
        let marked = self.marked_position(price)?;
        self.trading_cash(money_decimals)?
            .checked_add(marked)
            .ok_or_else(|| "wealth overflow".into())
    }

    /// Trading cash net of capital flows, rounded down to a money atom.
    pub fn trading_cash(&self, money_decimals: u8) -> Result<i128> {
        let (exact, factor) = self.exact_trading_cash_ratio(money_decimals)?;
        Ok(exact.div_euclid(factor))
    }

    /// Trading cash in 10^-18 settlement units and the count of those units
    /// in one money atom. Both booked capital and its residual are excluded.
    pub fn exact_trading_cash_ratio(&self, money_decimals: u8) -> Result<(i128, i128)> {
        let scale = crate::RESIDUAL_DECIMALS
            .checked_sub(money_decimals)
            .ok_or("money unit finer than the residual unit")?;
        let factor = 10i128.pow(u32::from(scale));
        self.cash_product_atoms
            .checked_sub(self.capital_total)
            .and_then(|c| c.checked_mul(factor))
            .and_then(|c| c.checked_sub(self.fee_residual()))
            .and_then(|c| c.checked_sub(self.capital_residual_total))
            .map(|exact| (exact, factor))
            .ok_or_else(|| "exact cash overflow".into())
    }

    /// Capital-neutral marked trading wealth in 10^-18 settlement units.
    /// Includes booked Funding and the exact signed fee/cash residuals.
    pub fn exact_trading_wealth(&self, price: i64, money_decimals: u8) -> Result<i128> {
        let (cash, factor) = self.exact_trading_cash_ratio(money_decimals)?;
        let marked = self.marked_position(price)?;
        marked.checked_mul(factor).and_then(|position| cash.checked_add(position))
            .ok_or_else(|| "exact trading wealth overflow".into())
    }

    pub fn missing_fees(&self) -> usize {
        self.missing_fee_count
    }

    /// Authoritative identity used by downstream evidence; repeated private
    /// and REST reports must not create another fill or restart its clock.
    pub fn recorded_trade(&self, id: u64) -> Option<std::borrow::Cow<'_, Trade>> {
        self.lookup_trade(id).ok().flatten()
    }

    pub fn lookup_trade(&self, id: u64) -> Result<Option<std::borrow::Cow<'_, Trade>>> {
        if let Some(trade) = self.trades.get(&id) {
            return Ok(Some(std::borrow::Cow::Borrowed(trade)));
        }
        Ok(self.archived_trades.get(&id)?.map(std::borrow::Cow::Owned))
    }

    fn store_trade(&mut self, trade: Trade) {
        if trade.complete() { self.complete_trades.insert(trade.id); }
        self.trades.insert(trade.id, trade);
    }

    fn store_existing_trade(&mut self, trade: Trade) -> Result<()> {
        if self.trades.contains_key(&trade.id) {
            self.store_trade(trade);
            Ok(())
        } else {
            self.archived_trades.replace(&trade.id, &trade)
        }
    }

    pub(crate) fn prepare_trade_frame(&mut self, incoming: usize) -> Result<()> {
        const HOT_TRADES: usize = 256;
        let moving = self.complete_trades.len().saturating_add(incoming).saturating_sub(HOT_TRADES)
            .min(incoming.saturating_add(1)).min(self.complete_trades.len());
        for _ in 0..moving {
            let id = *self.complete_trades.iter().next().ok_or("missing completed trade identity")?;
            let trade = self.trades.get(&id).ok_or("missing completed trade")?;
            self.archived_trades.insert(&id, trade)?;
            self.complete_trades.remove(&id);
            self.trades.remove(&id);
        }
        Ok(())
    }
    /// Booked trades and metadata changes between two successive ledger cuts.
    pub fn trade_changes<'a>(
        &'a self,
        after: &'a Self,
    ) -> impl Iterator<Item = (Option<&'a Trade>, &'a Trade)> {
        self.trades.diff(&after.trades).filter_map(|change| match change {
            imbl::ordmap::DiffItem::Add(_, trade) => Some((None, trade)),
            imbl::ordmap::DiffItem::Update { old: (_, old), new: (_, trade) } => {
                Some((Some(old), trade))
            }
            imbl::ordmap::DiffItem::Remove(..) => None,
        })
    }

    /// Newly booked cash identities between two successive ledger cuts.
    pub fn new_cash_ids<'a>(&'a self, after: &'a Self) -> impl Iterator<Item = &'a str> {
        self.cash_events.diff(&after.cash_events).filter_map(|change| match change {
            imbl::ordmap::DiffItem::Add(id, _) => Some(id.as_str()),
            _ => None,
        })
    }
    fn hot_cash(&self, id: &str) -> Option<(i128, i128, bool)> {
        self.cash_events.get(id).map(|delta| (*delta, self.cash_residuals.get(id).copied().unwrap_or(0),
            self.capital_events.contains(id)))
    }

    fn lookup_cash(&self, id: &str) -> Result<Option<(i128, i128, bool)>> {
        if let Some(row) = self.hot_cash(id) { return Ok(Some(row)); }
        if self.archived_cash.is_empty() { return Ok(None); }
        self.archived_cash.get(&id.to_owned())
    }

    /// Compare and archive only identities present before the outer WAL event.
    /// All new identities in a multi-fact frame remain visible to per-cut diffs.
    pub(crate) fn prepare_cash_frame(&mut self, incoming: usize) -> Result<()> {
        const HOT_CASH: usize = 256;
        let moving = self.cash_events.len().saturating_add(incoming).saturating_sub(HOT_CASH)
            .min(incoming.saturating_add(1)).min(self.cash_events.len());
        for _ in 0..moving {
            let id = self.cash_events.get_min().ok_or("missing hot cash identity")?.0.clone();
            let row = self.hot_cash(&id).ok_or("missing hot cash booking")?;
            self.archived_cash.insert(&id, &row)?;
            self.cash_events.remove(&id);
            self.cash_residuals.remove(&id);
            if row.2 { self.capital_events.remove(&id); self.archived_capital_count += 1; }
        }
        Ok(())
    }

    /// Query an identity across both tiers. Booking itself propagates a read
    /// failure before it can change cash, even after a diagnostic lookup fails.
    pub fn recorded_cash(&self, id: &str) -> Option<(i128, i128, bool)> {
        self.lookup_cash(id).ok().flatten()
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
mod tests {
    use super::*;

    #[test]
    fn booking_changes_include_late_fees_and_exclude_duplicate_notifications() -> Result<()> {
        let opening = Ledger::new("TEST".into(), 0);
        let mut booked = opening.clone();
        let mut trade = Trade {
            symbol: "TEST".into(),
            id: 17,
            native_trade_id: None,
            managed_order_id: None,
            managed_order_generation: None, forced_close_reason: None,
            side: 1,
            quantity: 2,
            price: 3,
            maker: Some(true),
            execution_ms: Some(4),
            fee: None,
            fee_residual: 0,
        };
        booked.trade(trade.clone())?;
        booked.trade(trade.clone())?;
        booked.cash_flow("receipt".into(), 10, 0, false)?;
        booked.cash_flow("receipt".into(), 10, 0, false)?;
        assert_eq!(opening.trade_changes(&booked).collect::<Vec<_>>(), vec![(None, &trade)]);
        assert_eq!(opening.new_cash_ids(&booked).collect::<Vec<_>>(), vec!["receipt"]);

        let mut completed = booked.clone();
        trade.fee = Some(1);
        trade.fee_residual = 2;
        completed.trade(trade.clone())?;
        completed.trade(trade.clone())?;
        assert_eq!(
            booked.trade_changes(&completed).collect::<Vec<_>>(),
            vec![(booked.trades.get(&trade.id), &trade)],
        );
        assert_eq!(booked.new_cash_ids(&completed).count(), 0);
        Ok(())
    }

    fn fill(id: u64, side: i64, quantity: i64, price: i64, fee: Option<i128>) -> Trade {
        Trade {
            symbol: "TEST".into(), id, native_trade_id: Some(id), managed_order_id: Some(1),
            managed_order_generation: None, forced_close_reason: None, side, quantity, price, maker: Some(true),
            execution_ms: Some(id), fee, fee_residual: 0,
        }
    }

    /// Funding cash is booked once per native income identity, whatever
    /// the replay; a historical Special settlement keeps its own identity
    /// and amount and is trading cash, never merged into the Regular row.
    /// The same identity with another amount is a conflict, not a rebook.
    #[test]
    fn funding_cash_is_booked_once_per_native_identity() -> Result<()> {
        let mut ledger = Ledger::new("TEST".into(), 1_000);
        ledger.cash_event("venue:income:FUNDING_FEE:71".into(), -3, 0)?;
        ledger.cash_event("venue:income:FUNDING_FEE:71".into(), -3, 0)?;
        ledger.cash_event("venue:income:SPECIAL_FUNDING_FEE:72".into(), -5, 0)?;
        ledger.cash_event("venue:income:SPECIAL_FUNDING_FEE:72".into(), -5, 0)?;
        assert_eq!(ledger.cash_product_atoms, 992);
        assert_eq!(ledger.cash_event_count(), 2);
        assert!(ledger.cash_event("venue:income:FUNDING_FEE:71".into(), -4, 0).is_err());
        assert_eq!(ledger.trading_cash(0)?, 992);
        Ok(())
    }

    /// A fill whose fee arrives late books its cash and position at once;
    /// the late fee books once and completes the fill, and the missing-fee
    /// count that blocks contingent valuation returns to zero.
    #[test]
    fn a_late_fee_is_booked_once_and_completes_the_fill() -> Result<()> {
        let mut ledger = Ledger::new("TEST".into(), 1_000);
        assert_eq!(ledger.trade(fill(5, 1, 2, 30, None))?, 2);
        assert_eq!((ledger.position, ledger.cash_product_atoms, ledger.missing_fees()), (2, 940, 1));
        assert_eq!(ledger.trade(fill(5, 1, 2, 30, Some(1)))?, 0);
        assert_eq!(ledger.trade(fill(5, 1, 2, 30, Some(1)))?, 0);
        assert_eq!((ledger.position, ledger.cash_product_atoms, ledger.missing_fees()), (2, 939, 0));
        assert!(ledger.trade(fill(5, 1, 2, 30, Some(2))).is_err());
        // A partial fill of another execution is its own identity.
        assert_eq!(ledger.trade(fill(6, -1, 1, 31, Some(1)))?, -1);
        assert_eq!((ledger.position, ledger.cash_product_atoms), (1, 969));
        Ok(())
    }

    /// Capital flows move the cash but not the trading wealth the loss
    /// budget is measured on: a deposit does not reset consumed loss, a
    /// withdrawal is not a loss.
    #[test]
    fn capital_flows_do_not_reset_the_consumed_loss() -> Result<()> {
        let mut ledger = Ledger::new("TEST".into(), 1_000);
        ledger.trade(fill(1, 1, 1, 100, Some(0)))?;
        ledger.trade(fill(2, -1, 1, 90, Some(0)))?;
        let before = ledger.trading_wealth(90, 0)?;
        ledger.cash_flow("deposit".into(), 500, 0, true)?;
        assert_eq!(ledger.trading_wealth(90, 0)?, before);
        assert_eq!(ledger.risk_wealth(90, 0)?, before + 500);
        ledger.cash_flow("withdrawal".into(), -200, 0, true)?;
        assert_eq!(ledger.trading_wealth(90, 0)?, before);
        assert_eq!(before, 990);
        Ok(())
    }

    /// An empty archive is omitted on write; the reader must take absence as
    /// empty (zero-position, zero-trade ledger survives a checkpoint), while a
    /// field the format does not define is still refused.
    #[test]
    fn empty_archives_round_trip_and_unknown_fields_are_refused() -> Result<()> {
        let ledger = Ledger::new("TEST".into(), 1_000);
        let text = serde_json::to_string(&ledger).map_err(|e| e.to_string())?;
        assert!(!text.contains("archived_trades") && !text.contains("archived_cash"));
        let restored: Ledger = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        assert_eq!(restored, ledger);
        assert_eq!((restored.trade_count(), restored.cash_event_count()), (0, 0));
        let mut value: serde_json::Value = serde_json::from_str(&text).map_err(|e| e.to_string())?;
        value.as_object_mut().ok_or("ledger is not an object")?.insert("unexpected".into(), 1.into());
        assert!(serde_json::from_value::<Ledger>(value).is_err());
        Ok(())
    }

    /// Recovery: the serialized ledger restores the same position, cash,
    /// fee completion and capital classification, so replay after restart
    /// neither rebooks nor forgets cash.
    #[test]
    fn recovery_restores_the_same_booked_economics() -> Result<()> {
        let mut ledger = Ledger::new("TEST".into(), 1_000);
        ledger.trade(fill(5, 1, 2, 30, None))?;
        ledger.cash_event("venue:income:FUNDING_FEE:9".into(), -2, 7)?;
        ledger.cash_flow("deposit".into(), 50, 0, true)?;
        let restored: Ledger = serde_json::from_str(&serde_json::to_string(&ledger).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        assert_eq!(
            (restored.position, restored.cash_product_atoms, restored.missing_fees(), restored.fee_residual()),
            (ledger.position, ledger.cash_product_atoms, ledger.missing_fees(), ledger.fee_residual()),
        );
        assert_eq!(restored.trading_wealth(30, 0)?, ledger.trading_wealth(30, 0)?);
        let mut replayed = restored.clone();
        replayed.trade(fill(5, 1, 2, 30, None))?;
        replayed.cash_event("venue:income:FUNDING_FEE:9".into(), -2, 7)?;
        assert_eq!(replayed.cash_product_atoms, ledger.cash_product_atoms);
        Ok(())
    }
}
