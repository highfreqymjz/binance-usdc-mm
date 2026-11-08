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
pub struct Config {
    pub symbol: String,
    pub initial_cash: i128,
    pub mandate: RiskMandate,
    pub rule_version: u64,
    pub maximum_orders: usize,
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
            ledger: Ledger::new(config.symbol.clone(), config.initial_cash),
            config,
            orders: BTreeMap::new(),
            sent: BTreeMap::new(),
            intent_rules: BTreeMap::new(),
            generation: 0,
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
                if self.intent_rules.get(client_id) != Some(&self.config.rule_version) {
                    return Err("stale intent rules".into());
                }
                if *self.sent.get(client_id).ok_or("missing intent")? {
                    return Err("ambiguous/already attempted: reconcile before resending".into());
                }
                self.check_exposure()?;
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
            Event::RulesChanged { version } => {
                if *version <= self.config.rule_version {
                    return Err("nonmonotonic rules version".into());
                }
                self.config.rule_version = *version;
            }
        }
        Ok(())
    }
    fn check_exposure(&self) -> Result<()> {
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
