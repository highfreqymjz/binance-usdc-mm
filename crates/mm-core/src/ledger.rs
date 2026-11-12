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
fn is_zero(v: &i128) -> bool {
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
    /// Number of recorded trades whose fee is still unknown; kept in step with `trades`
    /// so that `missing_fees` does not scan the whole trade history. Derived data:
    /// never serialized, recounted from `trades` on deserialization.
    #[serde(skip)]
    missing_fee_count: usize,
    /// Sum of `fee_residual` over the recorded trades whose fee is known;
    /// derived like `missing_fee_count`, recounted on deserialization.
    #[serde(skip)]
    fee_residual_total: i128,
}
#[derive(Deserialize)]
struct LedgerWire {
    symbol: String,
    position: i64,
    cash_product_atoms: i128,
    notional_multiplier: i128,
    trades: OrdMap<u64, Trade>,
    cash_events: OrdMap<String, i128>,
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
        Self {
            symbol: w.symbol,
            position: w.position,
            cash_product_atoms: w.cash_product_atoms,
            notional_multiplier: w.notional_multiplier,
            trades: w.trades,
            cash_events: w.cash_events,
            missing_fee_count,
            fee_residual_total,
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
            missing_fee_count: 0,
            fee_residual_total: 0,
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
    pub fn cash_event(&mut self, id: String, delta: i128) -> Result<()> {
        if id.is_empty() {
            return Err("empty cash event ID".into());
        }
        if let Some(old) = self.cash_events.get(&id) {
            return if *old == delta {
                Ok(())
            } else {
                Err("cash event ID conflict".into())
            };
        }
        let cash = self
            .cash_product_atoms
            .checked_add(delta)
            .ok_or("cash overflow")?;
        self.cash_product_atoms = cash;
        self.cash_events.insert(id, delta);
        Ok(())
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
    pub fn missing_fees(&self) -> usize {
        self.missing_fee_count
    }
    /// Accumulated `Trade::fee_residual`, in `10^-18` money units: the exact
    /// cash is `cash_product_atoms` (in money atoms) minus this.
    pub fn fee_residual(&self) -> i128 {
        self.fee_residual_total
    }
}
