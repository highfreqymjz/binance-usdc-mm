//! Reconciliation evidence shared by the durable runtime. It never invents missing fills.
use binance_protocol::{
    Result,
    account::{AccountUpdate, Balance, Position},
    private::Execution,
};
use imbl::OrdMap;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(from = "EvidenceWire")]
pub struct Evidence {
    pub order_ids: OrdMap<u64, String>,
    pub trade_owners: OrdMap<u64, String>,
    pub latest_orders: OrdMap<String, Execution>,
    pub balances: BTreeMap<String, (u64, Balance)>,
    pub positions: BTreeMap<String, (u64, Position)>,
    /// Sticky issues need explicit recovery evidence, never a timeout to clear.
    pub issues: BTreeSet<String>,
    pub account_reason: Option<String>,
    /// Reverse index of `order_ids` (client ID → exchange order ID), maintained together
    /// with it so that binding does not scan every exchange order ever seen.
    /// Derived data: never serialized, rebuilt from `order_ids` on deserialization.
    #[serde(skip)]
    client_order_ids: OrdMap<String, u64>,
}
#[derive(Deserialize)]
struct EvidenceWire {
    order_ids: OrdMap<u64, String>,
    trade_owners: OrdMap<u64, String>,
    latest_orders: OrdMap<String, Execution>,
    balances: BTreeMap<String, (u64, Balance)>,
    positions: BTreeMap<String, (u64, Position)>,
    issues: BTreeSet<String>,
    account_reason: Option<String>,
}
impl From<EvidenceWire> for Evidence {
    fn from(w: EvidenceWire) -> Self {
        let client_order_ids = w
            .order_ids
            .iter()
            .map(|(order_id, client)| (client.clone(), *order_id))
            .collect();
        Self {
            order_ids: w.order_ids,
            trade_owners: w.trade_owners,
            latest_orders: w.latest_orders,
            balances: w.balances,
            positions: w.positions,
            issues: w.issues,
            account_reason: w.account_reason,
            client_order_ids,
        }
    }
}
impl Evidence {
    pub fn bind(&mut self, e: &Execution) -> Result<()> {
        if let Some(id) = self.order_ids.get(&e.order_id)
            && id != &e.client_id
        {
            return Err("exchange order ID bound to conflicting client ID".into());
        }
        if let Some(order_id) = self.client_order_ids.get(&e.client_id)
            && *order_id != e.order_id
        {
            return Err("client ID reused across exchange orders".into());
        }
        if let Some(trade) = e.trade_id {
            if let Some(client) = self.trade_owners.get(&trade)
                && client != &e.client_id
            {
                return Err("trade ID bound to conflicting order".into());
            }
            self.trade_owners.insert(trade, e.client_id.clone());
        }
        self.order_ids.insert(e.order_id, e.client_id.clone());
        self.client_order_ids
            .insert(e.client_id.clone(), e.order_id);
        Ok(())
    }
    pub fn account(&mut self, a: &AccountUpdate, economic_position: i64) {
        for b in &a.balances {
            match self.balances.get(&b.asset) {
                Some((time, old)) if *time == a.event_ms && old != b => {
                    self.issues.insert(format!("ambiguous_balance:{}", b.asset));
                }
                Some((time, _)) if *time >= a.event_ms => {}
                _ => {
                    self.balances
                        .insert(b.asset.clone(), (a.event_ms, b.clone()));
                }
            }
        }
        for p in &a.positions {
            match self.positions.get(&p.symbol) {
                Some((time, old)) if *time == a.event_ms && old != p => {
                    self.issues
                        .insert(format!("ambiguous_position:{}", p.symbol));
                }
                Some((time, _)) if *time >= a.event_ms => {}
                _ => {
                    if p.quantity != economic_position {
                        self.issues
                            .insert(format!("position_reconciliation:{}", p.symbol));
                    }
                    if p.margin_type != "isolated" {
                        self.issues.insert("unsupported_margin_mode".into());
                    }
                    self.positions
                        .insert(p.symbol.clone(), (a.event_ms, p.clone()));
                }
            }
        }
        if !a.unsupported_positions.is_empty() {
            self.issues.insert("external_or_hedged_position".into());
        }
        if ![
            "DEPOSIT",
            "WITHDRAW",
            "ORDER",
            "FUNDING_FEE",
            "WITHDRAW_REJECT",
            "ADJUSTMENT",
            "INSURANCE_CLEAR",
            "ADMIN_DEPOSIT",
            "ADMIN_WITHDRAW",
            "MARGIN_TRANSFER",
            "MARGIN_TYPE_CHANGE",
            "ASSET_TRANSFER",
            "OPTIONS_PREMIUM_FEE",
            "OPTIONS_SETTLE_PROFIT",
            "AUTO_EXCHANGE",
            "COIN_SWAP_DEPOSIT",
            "COIN_SWAP_WITHDRAW",
        ]
        .contains(&a.reason.as_str())
        {
            self.issues.insert("unknown_account_reason".into());
        }
        // Funding/transfers require income identities and wallet reconciliation, not bc addition.
        if a.reason != "ORDER" {
            self.issues.insert("cash_reconciliation".into());
        }
        self.account_reason = Some(a.reason.clone());
    }
}
