//! Deterministic durable command pipeline. Transport is deliberately not a live broker.
use crate::{
    journal::Journal,
    ledger::{Ledger, Trade},
    orders::{Order, Pending, exposure_of},
    risk::RiskMandate,
};
use binance_protocol::Result;
use imbl::{OrdMap, OrdSet};
use serde::{Deserialize, Serialize};
use std::path::Path;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Accounting {
    pub units: binance_protocol::Units,
    pub money_scale: u8,
    pub fee_asset: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub symbol: String,
    pub initial_cash: i128,
    pub mandate: RiskMandate,
    pub rule_version: u64,
    pub maximum_orders: usize,
    #[serde(default)]
    pub accounting: Option<Accounting>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Init {
        config: Config,
    },
    Prepare {
        client_id: String,
        side: i64,
        total: i64,
        rule_version: u64,
    },
    SendAttempt {
        client_id: String,
    },
    ObserveOrder {
        client_id: String,
        total: i64,
        filled: i64,
        terminal: bool,
    },
    BeginCancel {
        client_id: String,
    },
    BeginAmend {
        client_id: String,
        total: i64,
    },
    Timeout {
        client_id: String,
    },
    Trade {
        client_id: String,
        trade: Trade,
    },
    Cash {
        id: String,
        delta: i128,
    },
    PrivateFrame {
        raw: String,
    },
    Execution {
        execution: binance_protocol::private::Execution,
    },
    Account {
        update: binance_protocol::account::AccountUpdate,
    },
    PrivateFault {
        reason: String,
    },
    RulesChanged {
        version: u64,
    },
}
/// Event-sourced state. Maps are persistent (structurally shared), so the copy that
/// `apply` makes for all-or-nothing transitions costs O(1) instead of O(history).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "StateWire")]
pub struct State {
    pub config: Config,
    pub ledger: Ledger,
    pub orders: OrdMap<String, Order>,
    pub sent: OrdMap<String, bool>,
    pub intent_rules: OrdMap<String, u64>,
    pub generation: u64,
    #[serde(default)]
    pub evidence: crate::private_state::Evidence,
    /// Client IDs of non-terminal orders. Terminal orders stay in `orders` so late
    /// duplicates and fills still deduplicate, but exposure and capacity scan only this.
    /// Derived data: never serialized, rebuilt from `orders` on deserialization.
    #[serde(skip)]
    active: OrdSet<String>,
}
/// Serialized form of `State`; the derived `active` index is rebuilt, never trusted.
#[derive(Deserialize)]
struct StateWire {
    config: Config,
    ledger: Ledger,
    orders: OrdMap<String, Order>,
    sent: OrdMap<String, bool>,
    intent_rules: OrdMap<String, u64>,
    generation: u64,
    #[serde(default)]
    evidence: crate::private_state::Evidence,
}
impl From<StateWire> for State {
    fn from(w: StateWire) -> Self {
        let active = w
            .orders
            .iter()
            .filter(|(_, order)| !order.terminal)
            .map(|(id, _)| id.clone())
            .collect();
        Self {
            config: w.config,
            ledger: w.ledger,
            orders: w.orders,
            sent: w.sent,
            intent_rules: w.intent_rules,
            generation: w.generation,
            evidence: w.evidence,
            active,
        }
    }
}
impl State {
    pub fn new(config: Config) -> Result<Self> {
        config.mandate.validate()?;
        if config.symbol.is_empty()
            || config.maximum_orders == 0
            || config.initial_cash != config.mandate.capital_product_atoms
        {
            return Err("invalid initial configuration".into());
        }
        Ok(Self {
            ledger: match &config.accounting {
                Some(a) => {
                    if a.fee_asset != "USDC" {
                        return Err("unsupported settlement asset".into());
                    }
                    Ledger::with_money_scale(
                        config.symbol.clone(),
                        config.initial_cash,
                        &a.units,
                        a.money_scale,
                    )?
                }
                None => Ledger::new(config.symbol.clone(), config.initial_cash),
            },
            config,
            orders: OrdMap::new(),
            sent: OrdMap::new(),
            intent_rules: OrdMap::new(),
            generation: 0,
            evidence: crate::private_state::Evidence::default(),
            active: OrdSet::new(),
        })
    }
    fn order(&mut self, id: &str) -> Result<&mut Order> {
        self.orders
            .get_mut(id)
            .ok_or("unknown local order requires reconciliation".into())
    }
    /// Non-terminal orders, i.e. every order that can still add reachable exposure.
    pub fn active_orders(&self) -> impl Iterator<Item = (&String, &Order)> + '_ {
        self.active
            .iter()
            .filter_map(|id| self.orders.get(id).map(|order| (id, order)))
    }
    /// Re-derive index membership after any event that may create or finish an order.
    fn sync_active(&mut self, id: &str) {
        match self.orders.get(id) {
            Some(order) if !order.terminal => {
                self.active.insert(id.to_owned());
            }
            _ => {
                self.active.remove(id);
            }
        }
    }
    pub fn apply(&mut self, event: &Event) -> Result<()> {
        let mut next = self.clone();
        next.apply_inner(event)?;
        next.generation = next
            .generation
            .checked_add(1)
            .ok_or("state version overflow")?;
        *self = next;
        Ok(())
    }
    fn apply_inner(&mut self, event: &Event) -> Result<()> {
        match event {
            Event::Init { .. } => return Err("duplicate initialization".into()),
            Event::Prepare {
                client_id,
                side,
                total,
                rule_version,
            } => {
                if client_id.is_empty()
                    || client_id.len() > 36
                    || !client_id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
                    || self.orders.contains_key(client_id)
                    || *rule_version != self.config.rule_version
                {
                    return Err("invalid intent identity/version".into());
                }
                if self.active.len() >= self.config.maximum_orders {
                    return Err("order storage capacity".into());
                }
                self.orders
                    .insert(client_id.clone(), Order::new(*side, *total)?);
                self.sync_active(client_id);
                self.sent.insert(client_id.clone(), false);
                self.intent_rules
                    .insert(client_id.clone(), self.config.rule_version);
                self.check_exposure()?;
            }
            Event::SendAttempt { client_id } => {
                if !matches!(
                    self.order(client_id)?.pending,
                    Pending::Place | Pending::Cancel | Pending::Amend { .. }
                ) {
                    return Err("command is not sendable".into());
                }
                if !matches!(self.order(client_id)?.pending, Pending::Cancel)
                    && self.intent_rules.get(client_id) != Some(&self.config.rule_version)
                {
                    return Err("stale intent rules".into());
                }
                if *self.sent.get(client_id).ok_or("missing intent")? {
                    return Err("ambiguous/already attempted: reconcile before resending".into());
                }
                if !matches!(self.order(client_id)?.pending, Pending::Cancel) {
                    self.check_exposure()?;
                }
                self.sent.insert(client_id.clone(), true);
            }
            Event::ObserveOrder {
                client_id,
                total,
                filled,
                terminal,
            } => {
                self.order(client_id)?
                    .reconcile(*total, *filled, *terminal)?;
                self.sync_active(client_id);
            }
            Event::BeginCancel { client_id } => {
                self.order(client_id)?.begin(Pending::Cancel)?;
                self.sent.insert(client_id.clone(), false);
                self.intent_rules
                    .insert(client_id.clone(), self.config.rule_version);
            }
            Event::BeginAmend { client_id, total } => {
                self.order(client_id)?
                    .begin(Pending::Amend { new_total: *total })?;
                self.check_exposure()?;
                self.sent.insert(client_id.clone(), false);
                self.intent_rules
                    .insert(client_id.clone(), self.config.rule_version);
            }
            Event::Timeout { client_id } => self.order(client_id)?.timeout(),
            Event::Trade { client_id, trade } => {
                let delta = self.ledger.trade(trade.clone())?;
                let own = self.order(client_id)?.fill(trade.id, trade.quantity)?;
                if own != delta {
                    return Err("ledger/order fill disagreement".into());
                }
            }
            Event::Cash { id, delta } => self.ledger.cash_event(id.clone(), *delta)?,
            Event::PrivateFrame { raw } => {
                let mut candidate = self.clone();
                match candidate.private_frame(raw) {
                    Ok(()) => *self = candidate,
                    Err(reason) => {
                        self.evidence
                            .issues
                            .insert(format!("private_fault:{reason}"));
                    }
                }
            }
            Event::Execution { execution } => self.execution(execution)?,
            Event::Account { update } => self.evidence.account(update, self.ledger.position),
            Event::PrivateFault { reason } => {
                self.evidence
                    .issues
                    .insert(format!("private_fault:{reason}"));
            }
            Event::RulesChanged { version } => {
                if *version <= self.config.rule_version {
                    return Err("nonmonotonic rules version".into());
                }
                self.config.rule_version = *version;
            }
        }
        Ok(())
    }
    fn private_frame(&mut self, raw: &str) -> Result<()> {
        let accounting = self
            .config
            .accounting
            .as_ref()
            .ok_or("missing accounting schema")?;
        let wrapper: serde_json::Value =
            serde_json::from_str(raw).map_err(|_| "malformed private JSON")?;
        let value = wrapper.get("data").unwrap_or(&wrapper);
        match value
            .get("e")
            .and_then(serde_json::Value::as_str)
            .ok_or("missing event type")?
        {
            "TRADE_LITE" | "ORDER_TRADE_UPDATE" => {
                let execution = binance_protocol::private::execution_with_money_scale(
                    raw.as_bytes(),
                    &accounting.units,
                    &self.config.symbol,
                    &accounting.fee_asset,
                    accounting.money_scale,
                )?;
                self.execution(&execution)
            }
            "ACCOUNT_UPDATE" => {
                let update = binance_protocol::account::decode(
                    raw.as_bytes(),
                    &self.config.symbol,
                    &accounting.units,
                    accounting.money_scale,
                )?;
                self.evidence.account(&update, self.ledger.position);
                Ok(())
            }
            event => Err(format!("requires recovery: {event}")),
        }
    }
    fn execution(&mut self, e: &binance_protocol::private::Execution) -> Result<()> {
        if e.symbol != self.config.symbol || ![-1, 1].contains(&e.side) {
            return Err("unexpected execution symbol/side".into());
        }
        self.evidence.bind(e)?;
        if !self.orders.contains_key(&e.client_id) {
            self.evidence
                .issues
                .insert(format!("orphan:{}", e.client_id));
            // A Lite event does not bound the original order size. Do not fabricate one.
            if let Some(total) = e.original_quantity {
                self.orders
                    .insert(e.client_id.clone(), Order::new(e.side, total)?);
            }
        }
        if let Some(order) = self.orders.get(&e.client_id)
            && order.side != e.side
        {
            return Err("execution side conflicts with intent".into());
        }
        if let Some(id) = e.trade_id {
            let trade = Trade {
                symbol: e.symbol.clone(),
                id,
                side: e.side,
                quantity: e.last_quantity,
                price: e.last_price,
                fee: e.fee,
            };
            self.ledger.trade(trade)?;
            // Late full events may create an order after Lite already recorded the economic fill.
            // Order trade identities are independently deduplicated.
            if let Some(order) = self.orders.get_mut(&e.client_id)
                && let Err(reason) = order.fill(id, e.last_quantity)
            {
                self.evidence
                    .issues
                    .insert(format!("order_fill:{}:{reason}", e.client_id));
            }
        }
        if e.status.is_some() {
            if let Some(old) = self.evidence.latest_orders.get(&e.client_id)
                && old.event_ms == e.event_ms
                && (old.status != e.status
                    || old.cumulative_quantity != e.cumulative_quantity
                    || old.original_quantity != e.original_quantity)
            {
                self.evidence
                    .issues
                    .insert(format!("ambiguous_order:{}", e.client_id));
            }
            let fresh = self
                .evidence
                .latest_orders
                .get(&e.client_id)
                .is_none_or(|old| e.event_ms > old.event_ms);
            if fresh {
                self.evidence
                    .latest_orders
                    .insert(e.client_id.clone(), e.clone());
            }
        }
        if let (Some(order), Some(fact)) = (
            self.orders.get_mut(&e.client_id),
            self.evidence.latest_orders.get(&e.client_id),
        ) {
            let cumulative = fact
                .cumulative_quantity
                .ok_or("missing cumulative quantity")?;
            let total = fact.original_quantity.ok_or("missing original quantity")?;
            if cumulative != order.filled {
                self.evidence
                    .issues
                    .insert(format!("fill_gap:{}", e.client_id));
            } else {
                self.evidence
                    .issues
                    .remove(&format!("fill_gap:{}", e.client_id));
                let terminal = matches!(
                    fact.status.as_deref(),
                    Some("FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH")
                );
                if terminal {
                    order.reconcile(total, cumulative, true)?;
                } else if matches!(order.pending, Pending::Place | Pending::UnknownPlace) {
                    order.reconcile(total, cumulative, false)?;
                }
                // Ordinary fills and duplicate NEWs cannot acknowledge a pending amend/cancel.
            }
        }
        self.sync_active(&e.client_id);
        Ok(())
    }
    fn check_exposure(&self) -> Result<()> {
        if !self.evidence.issues.is_empty() || self.ledger.missing_fees() != 0 {
            return Err("unresolved private evidence blocks new risk".into());
        }
        // Terminal orders have a zero remaining bound, so scanning the active index gives
        // the same bound as scanning all orders. A missing entry would understate exposure.
        let mut active = Vec::with_capacity(self.active.len());
        for id in &self.active {
            active.push(
                self.orders
                    .get(id)
                    .ok_or("active order index out of sync")?,
            );
        }
        let (lo, hi) = exposure_of(self.ledger.position, active)?;
        self.config.mandate.exposure(lo, hi)
    }
    pub fn restart(&mut self) {
        // Terminal orders never keep a pending command, so only active orders can time out.
        let sent: Vec<String> = self
            .active
            .iter()
            .filter(|id| self.sent.get(*id) == Some(&true))
            .cloned()
            .collect();
        for id in sent {
            if let Some(order) = self.orders.get_mut(&id) {
                order.timeout()
            }
        }
    }
}
pub struct DurableEngine {
    state: State,
    journal: Journal,
}
impl DurableEngine {
    pub fn create(path: &Path, config: Config, max_record: usize) -> Result<Self> {
        let state = State::new(config.clone())?;
        let mut journal = Journal::create(path, max_record)?;
        journal.append(&Event::Init { config })?;
        Ok(Self { state, journal })
    }
    pub fn apply(&mut self, event: Event) -> Result<u64> {
        let mut next = self.state.clone();
        next.apply(&event)?;
        let seq = self.journal.append(&event)?;
        self.state = next;
        Ok(seq)
    }
    pub fn state(&self) -> &State {
        &self.state
    }
    pub fn recover(path: &Path, max_record: usize) -> Result<State> {
        let records = Journal::read(path, max_record)?;
        let mut iter = records.into_iter();
        let first = iter.next().ok_or("empty journal")?;
        let Event::Init { config } =
            serde_json::from_value(first.payload).map_err(|e| e.to_string())?
        else {
            return Err("journal missing initialization".into());
        };
        let mut state = State::new(config)?;
        for r in iter {
            state.apply(&serde_json::from_value(r.payload).map_err(|e| e.to_string())?)?
        }
        state.restart();
        Ok(state)
    }
}
