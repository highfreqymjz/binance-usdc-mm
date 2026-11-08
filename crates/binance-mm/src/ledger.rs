//! Exact self-financing economic ledger, NOT the exchange wallet or margin balance.
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Trade {
    pub symbol: String,
    pub id: u64,
    pub side: i64,
    pub quantity: i64,
    pub price: i64,
    pub fee: Option<i128>,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    pub symbol: String,
    pub position: i64,
    pub cash_product_atoms: i128,
    notional_multiplier: i128,
    trades: BTreeMap<u64, Trade>,
    cash_events: BTreeMap<String, i128>,
}
impl Ledger {
    pub fn new(symbol: String, cash: i128) -> Self {
        Self {
            symbol,
            position: 0,
            cash_product_atoms: cash,
            notional_multiplier: 1,
            trades: BTreeMap::new(),
            cash_events: BTreeMap::new(),
        }
    }
    /// Construct an exact ledger whose cash and fees use the declared money scale.
    /// The legacy field name cash_product_atoms is retained for WAL schema continuity.
    pub fn with_money_scale(
        symbol: String,
        cash: i128,
        units: &binance_protocol::Units,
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
    /// Lite first, full later: position is updated once and the fee is filled in once.
    pub fn trade(&mut self, t: Trade) -> Result<i64> {
        if t.symbol != self.symbol || ![-1, 1].contains(&t.side) || t.quantity <= 0 || t.price <= 0
        {
            return Err("invalid trade".into());
        }
        if let Some(old) = self.trades.get(&t.id) {
            if old.side != t.side || old.quantity != t.quantity || old.price != t.price {
                return Err("conflicting trade ID".into());
            }
            if let (Some(a), Some(b)) = (old.fee, t.fee)
                && a != b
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
                self.cash_product_atoms = cash;
                self.trades.insert(t.id, t);
            }
            return Ok(0);
        }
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
        self.position = position;
        self.cash_product_atoms = cash;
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
        self.trades.values().filter(|t| t.fee.is_none()).count()
    }
}
