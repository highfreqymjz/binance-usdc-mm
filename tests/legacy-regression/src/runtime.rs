//! Deterministic durable state and command pipeline. Authenticated transport
//! uses the generation-bound, budgeted WAL gate in crate::transport.
use crate::{
    journal::Journal,
    ledger::{Ledger, Trade},
    orders::{Order, Pending},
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
/// Only authoritative command-specific evidence belongs here. A timeout,
/// generic transport ACK, or order-not-found response is not a confirmation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommandOutcome {
    Rejected,
    Confirmed {
        total: i64,
        filled: i64,
        terminal: bool,
    },
}
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandReceipt {
    pub generation: u64,
    pub outcome: CommandOutcome,
    pub evidence: String,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    Init {
        config: Config,
    },
    WirePrepared {
        client_id: String,
        generation: u64,
        price: Option<i64>,
        rules: binance_protocol::rules::LimitRules,
    },
    RequestLimits {
        version: u64,
        limits: std::collections::BTreeMap<String, crate::request_budget::Limit>,
        command_costs: std::collections::BTreeMap<String, crate::request_budget::Costs>,
        maximum_reservations: usize,
        maximum_windows: usize,
    },
    RequestCounters {
        time: crate::request_budget::TimeRange,
        snapshots: Vec<crate::request_budget::CounterSnapshot>,
    },
    RequestProtection {
        costs: crate::request_budget::Costs,
    },
    RequestRetire {
        time: crate::request_budget::TimeRange,
    },
    RequestCooldown {
        until_server_ms: u64,
    },
    BudgetedSendAttempt {
        client_id: String,
        generation: u64,
        now_ms: u64,
        version: u64,
        time: crate::request_budget::TimeRange,
    },

    Prepare {
        client_id: String,
        side: i64,
        total: i64,
        rule_version: u64,
    },
    SafetyInstall {
        policy: crate::safety::Policy,
    },
    SafetyHealth {
        health: crate::safety::Health,
    },
    SafetyTrip {
        reason: String,
    },
    ReserveRisk {
        client_id: String,
        reservation: crate::safety::Reservation,
    },
    ReleaseRisk {
        client_id: String,
    },
    ChargeExperiment {
        id: String,
        loss: i128,
    },
    DeadmanRequest {
        now_ms: u64,
    },
    DeadmanConfirmed {
        now_ms: u64,
        generation: u64,
        countdown_ms: u64,
    },
    SendAttemptAt {
        client_id: String,
        now_ms: u64,
    },
    PrepareReduce {
        client_id: String,
        rules: crate::safety::ExitRules,
    },
    CommandResult {
        client_id: String,
        receipt: CommandReceipt,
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
    /// Durable restart boundary; successful replay alone cannot authorize risk.
    RecoveryStarted,
    RulesChanged {
        version: u64,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "StateWire")]
pub struct State {
    pub config: Config,
    #[serde(default)]
    pub requests: Option<crate::request_budget::ManagedRequests>,
    #[serde(default)]
    pub wire_intents: OrdMap<String, crate::transport::WireIntent>,
    #[serde(default)]
    pub safety: Option<crate::safety::Safety>,
    #[serde(default)]
    pub reduce_only_orders: OrdSet<String>,
    pub ledger: Ledger,
    pub orders: OrdMap<String, Order>,
    pub sent: OrdMap<String, bool>,
    pub intent_rules: OrdMap<String, u64>,
    pub generation: u64,
    #[serde(default)]
    pub command_generations: OrdMap<String, u64>,
    #[serde(default)]
    pub command_receipts: OrdMap<String, CommandReceipt>,
    #[serde(default)]
    pub evidence: crate::private_state::Evidence,
    #[serde(skip)]
    active: OrdSet<String>,
}
#[derive(Deserialize)]
struct StateWire {
    config: Config,
    #[serde(default)]
    requests: Option<crate::request_budget::ManagedRequests>,
    #[serde(default)]
    wire_intents: OrdMap<String, crate::transport::WireIntent>,
    #[serde(default)]
    safety: Option<crate::safety::Safety>,
    #[serde(default)]
    reduce_only_orders: OrdSet<String>,
    ledger: Ledger,
    orders: OrdMap<String, Order>,
    sent: OrdMap<String, bool>,
    intent_rules: OrdMap<String, u64>,
    generation: u64,
    #[serde(default)]
    command_generations: OrdMap<String, u64>,
    #[serde(default)]
    command_receipts: OrdMap<String, CommandReceipt>,
    #[serde(default)]
    evidence: crate::private_state::Evidence,
}
impl From<StateWire> for State {
    fn from(w: StateWire) -> Self {
        let active = w
            .orders
            .iter()
            .filter(|(_, o)| !o.terminal)
            .map(|(id, _)| id.clone())
            .collect();
        Self {
            config: w.config,
            requests: w.requests,
            wire_intents: w.wire_intents,
            safety: w.safety,
            reduce_only_orders: w.reduce_only_orders,
            ledger: w.ledger,
            orders: w.orders,
            sent: w.sent,
            intent_rules: w.intent_rules,
            generation: w.generation,
            command_generations: w.command_generations,
            command_receipts: w.command_receipts,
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
            requests: None,
            wire_intents: OrdMap::new(),
            safety: None,
            reduce_only_orders: OrdSet::new(),
            orders: OrdMap::new(),
            sent: OrdMap::new(),
            intent_rules: OrdMap::new(),
            generation: 0,
            command_generations: OrdMap::new(),
            command_receipts: OrdMap::new(),
            evidence: crate::private_state::Evidence::default(),
            active: OrdSet::new(),
        })
    }
    fn order(&mut self, id: &str) -> Result<&mut Order> {
        self.orders
            .get_mut(id)
            .ok_or("unknown local order requires reconciliation".into())
    }
    pub fn active_orders(&self) -> impl Iterator<Item = (&String, &Order)> + '_ {
        self.active
            .iter()
            .filter_map(|id| self.orders.get(id).map(|o| (id, o)))
    }
    fn sync_active(&mut self, id: &str) {
        if self.orders.get(id).is_some_and(|o| !o.terminal) {
            self.active.insert(id.into());
        } else {
            self.active.remove(id);
        }
    }
    fn next_command(&mut self, id: &str) -> Result<()> {
        self.sync_active(id);
        let generation = self
            .command_generations
            .get(id)
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("command generation overflow")?;
        self.command_generations.insert(id.into(), generation);
        self.sent.insert(id.into(), false);
        self.intent_rules
            .insert(id.into(), self.config.rule_version);
        Ok(())
    }
    fn send_attempt(&mut self, client_id: &str) -> Result<()> {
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
        if !matches!(self.order(client_id)?.pending, Pending::Cancel)
            && !self.reduce_only_orders.contains(client_id)
        {
            self.check_exposure()?;
        }
        if self.reduce_only_orders.contains(client_id)
            && !matches!(self.orders[client_id].pending, Pending::Cancel)
        {
            let order = self
                .orders
                .get(client_id)
                .ok_or("missing emergency order")?;
            if !crate::safety::position_evidence_consistent(self)
                || self.ledger.position == 0
                || order.side != -self.ledger.position.signum()
                || order.remaining_bound()
                    > self
                        .ledger
                        .position
                        .checked_abs()
                        .ok_or("position overflow")?
            {
                return Err("emergency position changed before send".into());
            }
        }
        self.sent.insert(client_id.to_owned(), true);
        Ok(())
    }
    pub(crate) fn socket_authority(
        &self,
        id: &str,
        generation: u64,
        deadline_ms: u64,
    ) -> Result<()> {
        if self.command_generations.get(id) != Some(&generation) || self.sent.get(id) != Some(&true)
        {
            return Err("socket authorization generation mismatch".into());
        }
        let order = self.orders.get(id).ok_or("socket order missing")?;
        if !matches!(
            order.pending,
            Pending::Place | Pending::Cancel | Pending::Amend { .. }
        ) {
            return Err("socket authorization is no longer sendable".into());
        }
        if matches!(order.pending, Pending::Cancel) {
            return Ok(());
        }
        let mut check = self.clone();
        check
            .safety
            .as_mut()
            .ok_or("socket safety missing")?
            .tick(deadline_ms)?;
        if !self.reduce_only_orders.contains(id) {
            check.check_exposure()?;
        }
        Ok(())
    }
    fn command_result(&mut self, id: &str, receipt: &CommandReceipt) -> Result<()> {
        if receipt.evidence.trim().is_empty()
            || self.command_generations.get(id) != Some(&receipt.generation)
        {
            return Err("missing evidence or stale command generation".into());
        }
        if let Some(old) = self.command_receipts.get(id)
            && old.generation == receipt.generation
        {
            return if old == receipt {
                Ok(())
            } else {
                Err("conflicting command receipt".into())
            };
        }
        if self.sent.get(id) != Some(&true) {
            return Err("result for command without durable send attempt".into());
        }
        let order = self.order(id)?;
        match receipt.outcome {
            CommandOutcome::Rejected => order.reject_command()?,
            CommandOutcome::Confirmed {
                total,
                filled,
                terminal,
            } => {
                let valid = match order.pending {
                    Pending::Place | Pending::UnknownPlace => total == order.total,
                    Pending::Cancel | Pending::UnknownCancel => terminal && total == order.total,
                    Pending::Amend { new_total } | Pending::UnknownAmend { new_total } => {
                        total == new_total || (terminal && total == order.total)
                    }
                    Pending::None => false,
                };
                if !valid {
                    return Err("confirmation conflicts with command semantics".into());
                }
                // Cumulative evidence never fabricates missing trade records.
                order.reconcile(total, filled, terminal)?;
            }
        }
        self.sync_active(id);
        self.command_receipts.insert(id.into(), receipt.clone());
        Ok(())
    }
    pub fn apply(&mut self, event: &Event) -> Result<()> {
        let mut next = self.clone();
        next.apply_inner(event)?;
        if (next.ledger != self.ledger
            || next.evidence.issues != self.evidence.issues
            || matches!(
                event,
                Event::Account { .. } | Event::PrivateFrame { .. } | Event::Execution { .. }
            ))
            && let Some(safety) = &mut next.safety
        {
            safety.health = None;
        }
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
            Event::WirePrepared {
                client_id,
                generation,
                price,
                rules,
            } => {
                let intent = crate::transport::WireIntent::build(
                    self,
                    client_id,
                    *generation,
                    *price,
                    rules,
                )?;
                if self
                    .wire_intents
                    .get(client_id)
                    .is_some_and(|i| i.generation == *generation)
                {
                    return Err("wire intent already bound for this generation".into());
                }
                self.wire_intents.insert(client_id.clone(), intent);
            }
            Event::RequestLimits {
                version,
                limits,
                command_costs,
                maximum_reservations,
                maximum_windows,
            } => {
                if self.requests.is_some() || !self.orders.is_empty() {
                    return Err(
                        "request policy already installed; explicit migration required".into(),
                    );
                }
                self.requests = Some(crate::request_budget::ManagedRequests::new(
                    *version,
                    limits.clone(),
                    command_costs.clone(),
                    *maximum_reservations,
                    *maximum_windows,
                )?);
            }
            Event::RequestCounters { time, snapshots } => {
                self.requests
                    .as_mut()
                    .ok_or("request policy not installed")?
                    .budget
                    .reconcile(*time, snapshots)?;
            }
            Event::RequestProtection { costs } => {
                self.requests
                    .as_mut()
                    .ok_or("request policy not installed")?
                    .budget
                    .protect(costs.clone())?;
            }
            Event::RequestRetire { time } => {
                self.requests
                    .as_mut()
                    .ok_or("request policy not installed")?
                    .budget
                    .retire_completed(*time)?;
            }
            Event::RequestCooldown { until_server_ms } => {
                self.requests
                    .as_mut()
                    .ok_or("request policy not installed")?
                    .budget
                    .cooldown(*until_server_ms);
            }
            Event::BudgetedSendAttempt {
                client_id,
                generation,
                now_ms,
                version,
                time,
            } => {
                if self.command_generations.get(client_id) != Some(generation) {
                    return Err("stale budgeted command generation".into());
                }
                if !self
                    .wire_intents
                    .get(client_id)
                    .is_some_and(|i| i.generation == *generation)
                {
                    return Err(
                        "budgeted send requires durable generation-bound wire intent".into(),
                    );
                }
                let order = self
                    .orders
                    .get(client_id)
                    .ok_or("missing budgeted command")?;
                let (kind, purpose) = match order.pending {
                    Pending::Cancel => ("cancel", crate::request_budget::Purpose::Safety),
                    Pending::Place if self.reduce_only_orders.contains(client_id) => {
                        ("reduce", crate::request_budget::Purpose::Safety)
                    }
                    Pending::Place => ("place", crate::request_budget::Purpose::IncreaseRisk),
                    Pending::Amend { .. } => {
                        ("amend", crate::request_budget::Purpose::IncreaseRisk)
                    }
                    _ => return Err("uncertain command cannot be retried".into()),
                };
                self.safety
                    .as_mut()
                    .ok_or("budgeted sends require independent safety")?
                    .tick(*now_ms)?;
                let managed = self
                    .requests
                    .as_mut()
                    .ok_or("request policy not installed")?;
                let costs = managed
                    .command_costs
                    .get(kind)
                    .ok_or("missing capability costs")?
                    .clone();
                let id = format!("command/{client_id}/{generation}");
                let serial = managed
                    .budget
                    .reserve(&id, *version, costs, *time, purpose)?;
                managed.budget.begin_attempt(&id, *version, serial, *time)?;
                self.send_attempt(client_id)?;
            }
            Event::SafetyInstall { policy } => {
                if self.safety.is_some() || !self.orders.is_empty() {
                    return Err("safety policy must be installed once before orders".into());
                }
                self.safety = Some(crate::safety::Safety::new(policy.clone())?);
            }
            Event::SafetyHealth { health } => {
                let mark_wealth = self.ledger.wealth(health.mark)?;
                let loss = self
                    .config
                    .initial_cash
                    .checked_sub(mark_wealth)
                    .ok_or("loss arithmetic overflow")?
                    .max(0);
                let safety = self.safety.as_mut().ok_or("safety not installed")?;
                safety.tick(health.observed_at_ms)?;
                if !self.evidence.issues.is_empty() || self.ledger.missing_fees() != 0 {
                    return Err("unresolved facts cannot grant health".into());
                }
                safety.consumed_loss = safety.consumed_loss.max(loss);
                safety.health = Some(health.clone());
            }
            Event::SafetyTrip { reason } => {
                if reason.trim().is_empty() {
                    return Err("missing trip reason".into());
                }
                let safety = self.safety.as_mut().ok_or("safety not installed")?;
                safety.emergency_reason = Some(reason.clone());
                safety.health = None;
            }
            Event::ReserveRisk {
                client_id,
                reservation,
            } => {
                if self.orders.contains_key(client_id) {
                    return Err("reserve before preparing order".into());
                }
                let safety = self.safety.as_mut().ok_or("safety not installed")?;
                safety.reserve(client_id, reservation.clone())?;
                safety.check_budget(&self.config.mandate)?;
            }
            Event::ReleaseRisk { client_id } => {
                if self.orders.get(client_id).is_some_and(|o| !o.terminal) {
                    return Err("cannot release possibly live order reservation".into());
                }
                self.safety
                    .as_mut()
                    .ok_or("safety not installed")?
                    .reservations
                    .remove(client_id);
            }
            Event::ChargeExperiment { id, loss } => {
                self.safety
                    .as_mut()
                    .ok_or("safety not installed")?
                    .charge_experiment(id, *loss)?;
            }
            Event::DeadmanRequest { now_ms } => {
                if !self.evidence.issues.is_empty() || self.ledger.missing_fees() != 0 {
                    return Err("unresolved facts prohibit deadman renewal".into());
                }
                let safety = self.safety.as_mut().ok_or("safety not installed")?;
                safety.tick(*now_ms)?;
                safety.request_renewal(self.config.rule_version)?;
            }
            Event::DeadmanConfirmed {
                now_ms,
                generation,
                countdown_ms,
            } => {
                let safety = self.safety.as_mut().ok_or("safety not installed")?;
                safety.tick(*now_ms)?;
                safety.confirm_renewal(*generation, *countdown_ms)?;
            }
            Event::SendAttemptAt { client_id, now_ms } => {
                if self.requests.is_some() {
                    return Err("use atomic budgeted send gate".into());
                }
                self.safety
                    .as_mut()
                    .ok_or("safety not installed")?
                    .tick(*now_ms)?;
                self.send_attempt(client_id)?;
            }
            Event::PrepareReduce { client_id, rules } => {
                if self
                    .safety
                    .as_ref()
                    .and_then(|s| s.emergency_reason.as_ref())
                    .is_none()
                {
                    return Err("independent emergency path not activated".into());
                }
                let crate::safety::EmergencyStep::ReduceOnlyMarket { side, quantity } =
                    crate::safety::emergency_step(self, rules)?
                else {
                    return Err("emergency exit is not currently safe/legal".into());
                };
                if !valid_client_id(client_id) || self.orders.contains_key(client_id) {
                    return Err("invalid or reused emergency order identity".into());
                }
                self.orders
                    .insert(client_id.clone(), Order::new(side, quantity)?);
                self.reduce_only_orders.insert(client_id.clone());
                self.next_command(client_id)?;
            }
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
                self.next_command(client_id)?;
                self.check_exposure()?;
            }
            Event::CommandResult { client_id, receipt } => {
                self.command_result(client_id, receipt)?;
                if let Some(managed) = &mut self.requests {
                    let id = format!("command/{client_id}/{}", receipt.generation);
                    if let Some(reservation) = managed.budget.reservations.get(&id) {
                        let serial = reservation.serial;
                        managed.budget.resolve(&id, serial)?;
                    }
                }
            }
            Event::SendAttempt { client_id } => {
                if self.requests.is_some() {
                    return Err("use atomic budgeted send gate".into());
                }
                if self.safety.is_some() {
                    return Err("safety-managed sends require current monotonic timestamp".into());
                }
                self.send_attempt(client_id)?;
            }
            Event::ObserveOrder {
                client_id,
                total,
                filled,
                terminal,
            } => {
                let order = self.order(client_id)?;
                let pending = order.pending;
                if !terminal && *total != order.total {
                    return Err("uncorrelated snapshot cannot confirm a quantity amendment".into());
                }
                order.reconcile(*total, *filled, *terminal)?;
                // A live snapshot is not proof that a cancel/amend failed: the
                // request may take effect after the query's matching-engine cut.
                if !terminal
                    && matches!(
                        pending,
                        Pending::Cancel
                            | Pending::UnknownCancel
                            | Pending::Amend { .. }
                            | Pending::UnknownAmend { .. }
                    )
                {
                    order.pending = pending;
                }
                self.sync_active(client_id);
            }
            Event::BeginCancel { client_id } => {
                self.order(client_id)?.begin(Pending::Cancel)?;
                self.next_command(client_id)?;
            }
            Event::BeginAmend { client_id, total } => {
                if self.reduce_only_orders.contains(client_id) {
                    return Err("emergency market orders cannot be amended".into());
                }
                self.order(client_id)?
                    .begin(Pending::Amend { new_total: *total })?;
                self.check_exposure()?;
                self.next_command(client_id)?;
            }
            Event::Timeout { client_id } => {
                self.order(client_id)?.timeout();
                if let (Some(managed), Some(generation)) =
                    (&mut self.requests, self.command_generations.get(client_id))
                {
                    let id = format!("command/{client_id}/{generation}");
                    if let Some(reservation) = managed.budget.reservations.get(&id) {
                        let serial = reservation.serial;
                        managed.budget.mark_unknown(&id, serial)?;
                    }
                }
            }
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
            Event::RecoveryStarted => {
                self.restart();
                self.evidence.issues.insert("recovery_required".into());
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
        if let Some(safety) = &self.safety {
            if !safety.healthy(self.config.rule_version) || !safety.armed() {
                return Err("health or confirmed deadman permit expired".into());
            }
            for (id, order) in self.active_orders() {
                if !order.terminal
                    && !self.reduce_only_orders.contains(id)
                    && !safety.reservations.contains_key(id)
                {
                    return Err("missing shared risk reservation".into());
                }
            }
            safety.check_budget(&self.config.mandate)?;
        }
        if !self.evidence.issues.is_empty() || self.ledger.missing_fees() != 0 {
            return Err("unresolved private evidence blocks new risk".into());
        }
        let (lo, hi) =
            crate::orders::exposure_of(self.ledger.position, self.active_orders().map(|(_, o)| o))?;
        self.config.mandate.exposure(lo, hi)
    }
    pub fn restart(&mut self) {
        if let Some(managed) = &mut self.requests {
            managed.budget.after_restart();
        }
        if let Some(safety) = &mut self.safety {
            safety.restart();
        }
        let sent: Vec<_> = self
            .active
            .iter()
            .filter(|id| self.sent.get(*id) == Some(&true))
            .cloned()
            .collect();
        for id in sent {
            if let Some(order) = self.orders.get_mut(&id) {
                order.timeout();
            }
        }
    }
}
pub struct DurableEngine {
    state: State,
    journal: Journal,
    // Process-local high water includes rejected inputs; rejection must not
    // let a later caller rewind time to resurrect an expired permit.
    observed_clock: Option<u64>,
}
impl DurableEngine {
    pub fn create(path: &Path, config: Config, max_record: usize) -> Result<Self> {
        let state = State::new(config.clone())?;
        let mut journal = Journal::create(path, max_record)?;
        journal.append(&Event::Init { config })?;
        Ok(Self {
            state,
            journal,
            observed_clock: None,
        })
    }
    pub fn apply(&mut self, event: Event) -> Result<u64> {
        let now = match &event {
            Event::SafetyHealth { health } => Some(health.observed_at_ms),
            Event::DeadmanRequest { now_ms }
            | Event::DeadmanConfirmed { now_ms, .. }
            | Event::SendAttemptAt { now_ms, .. }
            | Event::BudgetedSendAttempt { now_ms, .. } => Some(*now_ms),
            _ => None,
        };
        if let Some(now) = now {
            if self.observed_clock.is_some_and(|last| now < last) {
                return Err("process monotonic clock regression".into());
            }
            self.observed_clock = Some(now);
        }
        let mut next = self.state.clone();
        next.apply(&event)?;
        let seq = self.journal.append(&event)?;
        self.state = next;
        Ok(seq)
    }
    pub fn observe_health(
        &mut self,
        book: &crate::book::Book,
        health: crate::safety::Health,
    ) -> Result<u64> {
        if book.symbol != self.state.config.symbol
            || !book.tradable()
            || book.epoch != health.book_epoch
            || book.last != health.book_sequence
        {
            return self.apply(Event::SafetyTrip {
                reason: "invalid or mismatched L2 health evidence".into(),
            });
        }
        self.apply(Event::SafetyHealth { health })
    }
    pub fn state(&self) -> &State {
        &self.state
    }
    pub fn recover(path: &Path, max_record: usize) -> Result<State> {
        let records = Journal::read(path, max_record)?;
        let mut state = Self::replay(records)?;
        state.restart();
        Ok(state)
    }
    /// Continues the same WAL under an exclusive lock. The recovery boundary is
    /// durable before callers can apply additional facts or cancellation intents.
    pub fn resume(path: &Path, max_record: usize) -> Result<Self> {
        let (journal, records) = Journal::resume(path, max_record)?;
        let state = Self::replay(records)?;
        let mut engine = Self {
            state,
            journal,
            observed_clock: None,
        };
        engine.apply(Event::RecoveryStarted)?;
        Ok(engine)
    }
    fn replay(records: Vec<crate::journal::Record>) -> Result<State> {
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
        Ok(state)
    }
}

fn valid_client_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 36
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}

#[cfg(test)]
mod fault_tests {
    use super::*;
    #[test]
    fn fsync_failure_never_returns_send_authorization_or_commits_memory() {
        let config: Config =
            serde_json::from_str(include_str!("../fixtures/lifecycle-config.json")).unwrap();
        let mut state = State::new(config).unwrap();
        state
            .apply(&Event::Prepare {
                client_id: "fault".into(),
                side: 1,
                total: 1,
                rule_version: 1,
            })
            .unwrap();
        let before = serde_json::to_vec(&state).unwrap();
        let mut engine = DurableEngine {
            state,
            journal: crate::journal::fault_tests::sync_failure_writer(),
            observed_clock: None,
        };
        assert!(
            engine
                .apply(Event::SendAttempt {
                    client_id: "fault".into()
                })
                .unwrap_err()
                .contains("fsync")
        );
        assert_eq!(before, serde_json::to_vec(engine.state()).unwrap());
        assert!(!engine.state().sent["fault"]);
        assert!(
            engine
                .apply(Event::SendAttempt {
                    client_id: "fault".into()
                })
                .unwrap_err()
                .contains("poisoned")
        );
        assert_eq!(before, serde_json::to_vec(engine.state()).unwrap());
    }
}
