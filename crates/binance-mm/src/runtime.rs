//! Deterministic durable command pipeline. Transport is deliberately not a live broker.
use crate::{
    journal::Journal,
    ledger::{Ledger, Trade},
    orders::{Order, Pending, exposure},
    risk::RiskMandate,
};
use binance_protocol::Result;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, path::Path};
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
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct State {
    pub config: Config,
    pub ledger: Ledger,
    pub orders: BTreeMap<String, Order>,
    pub sent: BTreeMap<String, bool>,
    pub intent_rules: BTreeMap<String, u64>,
    pub generation: u64,
    #[serde(default)]
    pub evidence: crate::private_state::Evidence,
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
            orders: BTreeMap::new(),
            sent: BTreeMap::new(),
            intent_rules: BTreeMap::new(),
            generation: 0,
            evidence: crate::private_state::Evidence::default(),
        })
    }
    fn order(&mut self, id: &str) -> Result<&mut Order> {
        self.orders
            .get_mut(id)
            .ok_or("unknown local order requires reconciliation".into())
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
                if self.orders.values().filter(|o| !o.terminal).count()
                    >= self.config.maximum_orders
                {
                    return Err("order storage capacity".into());
                }
                self.orders
                    .insert(client_id.clone(), Order::new(*side, *total)?);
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
        Ok(())
    }
    fn check_exposure(&self) -> Result<()> {
        if !self.evidence.issues.is_empty() || self.ledger.missing_fees() != 0 {
            return Err("unresolved private evidence blocks new risk".into());
        }
        let orders = self.orders.values().cloned().collect::<Vec<_>>();
        let (lo, hi) = exposure(self.ledger.position, &orders)?;
        self.config.mandate.exposure(lo, hi)
    }
    pub fn restart(&mut self) {
        for (id, order) in &mut self.orders {
            if self.sent.get(id) == Some(&true) {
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
