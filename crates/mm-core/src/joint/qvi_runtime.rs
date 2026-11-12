//! Versioned continuous-value artifact and authoritative-state binding.
use super::{
    belief_qvi::{self, Model},
    control::{Delivered, Plan},
    controller::{self, Identity},
    qvi::{self, InformationModel},
    value_cache,
};
use crate::{
    Result,
    engine::{CommandStatus, State as EngineState},
};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Feature {
    SlotPrice {
        side: i8,
        index: usize,
    },
    SlotUnfilledLots {
        side: i8,
        index: usize,
    },
    Reference,
    MarkPrice,
    MarkReceiptAge,
    BestBid,
    BestAsk,
    /// Exact FSM request fields; these do not assert that an order is effective.
    OrderPrice {
        order_id: u64,
    },
    OrderUnfilledLots {
        order_id: u64,
    },
    IntentAge {
        command_id: u64,
    },
    Inventory,
    Cash,
    MarketAge,
    Time,
    ObservedMemory {
        channel: usize,
        basis: usize,
    },
    RemainingRequests,
    RiskBudget {
        index: usize,
    },
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Binding {
    /// First n-1 dimensions are the joint posterior probabilities. Every other
    /// coordinate has an explicit, causal source rather than arbitrary input.
    pub features: Vec<Feature>,
    /// Hash of each discrete authoritative ledger/order/FSM/resource signature.
    pub mode_signatures: Vec<String>,
    /// Per-feature observation contract, parallel to `features`. Empty means
    /// every observed feature is `Predicted { tolerance: 0 }` (exact).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub observation: Vec<FeatureObservation>,
}
/// How a bound coordinate relates to the value received for it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum FeatureObservation {
    /// The model propagates the coordinate. The received value must agree
    /// within `tolerance` and then replaces it.
    Predicted { tolerance: f64 },
    /// Exogenous known condition (index, book, clock): the received value is
    /// the coordinate. Between receipts the model holds its own propagation,
    /// which is never compared against the receipt.
    Conditioned,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Artifact {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub execution: Option<super::parametric::Execution>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contract_hash: Option<String>,
    pub model: Model,
    pub value: qvi::ValueFunction,
    pub binding: Binding,
    pub expires_ns: u64,
    pub maximum_review_seconds: f64,
    /// Ephemeral acceleration state; never part of release identity or WAL semantics.
    #[serde(skip)]
    pub value_cache: Option<value_cache::ValueCache>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Proposal {
    pub identity: Identity,
    pub artifact_hash: String,
    pub engine_sequence: u64,
    pub information_sequence: u64,
    pub account_version: u64,
    pub now_ns: u64,
    pub expires_ns: u64,
    pub decision: qvi::Decision,
    pub plan: Plan,
}
pub fn mode_signature(state: &EngineState) -> Result<String> {
    let orders: Vec<_> = state
        .orders
        .iter()
        .map(|(id, o)| {
            (
                *id,
                o.generation,
                o.price,
                o.order.total,
                o.order.filled,
                o.order.terminal,
                o.order.pending,
                o.reduce_only,
            )
        })
        .collect();
    let commands: Vec<_> = state
        .commands
        .iter()
        .filter(|(_, c)| {
            !matches!(
                c.status,
                CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned
            )
        })
        .map(|(id, c)| (*id, c.status))
        .collect();
    controller::fingerprint(&(state.ledger.position, orders, commands))
}
impl Artifact {
    pub fn build(
        request: &belief_qvi::Request,
        binding: Binding,
        expires_ns: u64,
        maximum_review_seconds: f64,
    ) -> Result<Self> {
        let value = request.solve()?;
        let cache_capacity = value.domain.size().unwrap_or(1).clamp(100, 10_000);
        if binding.features.len() + request.model.hidden_states - 1 != request.model.dimension
            || binding.mode_signatures.len() != request.model.modes.len()
            || !maximum_review_seconds.is_finite()
            || maximum_review_seconds <= 0.0
        {
            return Err("continuous value binding dimension mismatch".into());
        }
        Ok(Self {
            execution: None,
            contract_hash: None,
            model: request.model.clone(),
            value,
            binding,
            expires_ns,
            maximum_review_seconds,
            value_cache: Some(value_cache::ValueCache::new(cache_capacity)?),
        })
    }
    pub fn information_state(
        &self,
        state: &EngineState,
        delivered: &Delivered,
    ) -> Result<qvi::State> {
        if !self
            .model
            .identity
            .same_market_rules(&state.config.contract.identity)
        {
            return Err("continuous policy belongs to another account/product".into());
        }
        if let Some(continuous) = &state.continuous_state {
            if state.continuous_time != Some(delivered.time) {
                return Err("continuous posterior has not consumed current evidence".into());
            }
            self.check_received(state, continuous, delivered)?;
            return Ok(continuous.clone());
        }
        Err("observed local belief must be initialized from causal evidence".into())
    }
    /// Discrete authoritative execution signature the binding's modes refer to.
    pub fn execution_signature(&self, state: &EngineState) -> Result<String> {
        if let Some(execution) = &self.execution {
            execution.signature(state, &self.binding.features)
        } else {
            mode_signature(state)
        }
    }
    fn rule(&self, feature: usize) -> FeatureObservation {
        self.binding
            .observation
            .get(feature)
            .cloned()
            .unwrap_or(FeatureObservation::Predicted { tolerance: 0.0 })
    }
    /// Received value of every bound feature; None for unobserved resources.
    fn observed(&self, state: &EngineState, delivered: &Delivered) -> Result<Vec<Option<f64>>> {
        let mut values = Vec::with_capacity(self.binding.features.len());
        for feature in &self.binding.features {
            let observed = match feature {
                Feature::SlotPrice { side, index } => Some(
                    super::parametric::Slot {
                        side: *side,
                        index: *index,
                    }
                    .order(state)
                    .map_or(0., |(_, o)| {
                        o.price as f64 / state.config.contract.units().tick as f64
                    }),
                ),
                Feature::SlotUnfilledLots { side, index } => Some(
                    super::parametric::Slot {
                        side: *side,
                        index: *index,
                    }
                    .order(state)
                    .map_or(0., |(_, o)| {
                        (o.order.total - o.order.filled) as f64
                            / state.config.contract.units().lot as f64
                    }),
                ),
                Feature::Reference => Some(delivered.reference),
                Feature::MarkPrice => Some(
                    state
                        .official_mark
                        .as_ref()
                        .ok_or("official mark evidence missing")?
                        .price_atoms as f64
                        / state.config.contract.units().tick as f64,
                ),
                Feature::MarkReceiptAge => Some(
                    delivered.time
                        - state
                            .official_mark
                            .as_ref()
                            .ok_or("official mark evidence missing")?
                            .receive_ns as f64
                            / 1e9,
                ),
                Feature::BestBid | Feature::BestAsk => {
                    if let Some(h) = &state.system_health {
                        if !h.book.is_usable(state.clock_ns) {
                            return Err("canonical book invalid for observed feature".into());
                        }
                    } else if state.book.invalid.is_some() {
                        return Err("canonical book invalid for observed feature".into());
                    }
                    let value = if matches!(feature, Feature::BestBid) {
                        state.book.bids.last_key_value()
                    } else {
                        state.book.asks.first_key_value()
                    };
                    let (price, _) = value.ok_or("canonical best price missing")?;
                    let coverage = state
                        .book
                        .coverage
                        .as_ref()
                        .ok_or("canonical coverage missing")?;
                    if *price < coverage.bid_floor || *price > coverage.ask_ceiling {
                        return Err("best price outside canonical coverage".into());
                    }
                    Some(*price as f64 / state.config.contract.units().tick as f64)
                }
                Feature::OrderPrice { order_id } => {
                    Some(state.orders.get(order_id).map_or(0.0, |o| {
                        o.price as f64 / state.config.contract.units().tick as f64
                    }))
                }
                Feature::OrderUnfilledLots { order_id } => {
                    Some(state.orders.get(order_id).map_or(0.0, |o| {
                        if o.order.terminal {
                            0.0
                        } else {
                            (o.order.total - o.order.filled) as f64
                                / state.config.contract.units().lot as f64
                        }
                    }))
                }
                Feature::IntentAge { command_id } => {
                    Some(if let Some(intent) = state.commands.get(command_id) {
                        let age = delivered.time - intent.created_ns as f64 / 1e9;
                        if !age.is_finite() || age < 0.0 {
                            return Err("intent age predates durable creation".into());
                        }
                        age
                    } else {
                        0.0
                    })
                }
                Feature::Inventory => Some(delivered.inventory as f64),
                Feature::Cash => Some(delivered.cash),
                Feature::MarketAge => Some(delivered.time - delivered.market_source_time),
                Feature::Time => Some(delivered.time),
                _ => None,
            };
            values.push(observed);
        }
        Ok(values)
    }
    /// Applies the released observation contract to a propagated posterior.
    /// Conditioned coordinates take the received value; predicted ones must
    /// agree within their tolerance. Support is checked by the caller.
    pub fn condition(
        &self,
        state: &EngineState,
        information: &qvi::State,
        delivered: &Delivered,
    ) -> Result<qvi::State> {
        let mut next = information.clone();
        let offset = self.model.hidden_states - 1;
        for (i, observed) in self.observed(state, delivered)?.into_iter().enumerate() {
            let Some(observed) = observed else { continue };
            let coordinate = next
                .coordinates
                .get_mut(offset + i)
                .ok_or("continuous information state dimension mismatch")?;
            // A NaN distance is never within tolerance.
            let agrees = |tolerance: f64| (*coordinate - observed).abs() <= tolerance;
            if let FeatureObservation::Predicted { tolerance } = self.rule(i)
                && !agrees(tolerance)
            {
                return Err(
                    "received feature outside joint reset/continuous observation support".into(),
                );
            }
            *coordinate = observed;
        }
        Ok(next)
    }
    /// Deterministic causal prior after start, outage or restart: hidden law and
    /// unobserved coordinates from the release, spent path-risk resources from
    /// the durable ledger, the released mode matching the authoritative
    /// execution state (fewest resources first), then the observation contract.
    pub fn rewarm(
        &self,
        state: &EngineState,
        prior: &qvi::State,
        delivered: &Delivered,
    ) -> Result<qvi::State> {
        let signature = self.execution_signature(state)?;
        let mode = self
            .binding
            .mode_signatures
            .iter()
            .enumerate()
            .filter(|(_, s)| **s == signature)
            .map(|(i, _)| i)
            .min_by_key(|i| (self.model.modes.get(*i).map(|m| m.resource_rank), *i))
            .ok_or("authoritative execution state outside released modes")?;
        let mut next = qvi::State {
            mode,
            coordinates: prior.coordinates.clone(),
        };
        if self.model.risk_budgets.len() != state.continuous_resources.len() {
            return Err("path-risk resource dimension mismatch".into());
        }
        for (budget, resource) in self
            .model
            .risk_budgets
            .iter()
            .zip(&state.continuous_resources)
        {
            *next
                .coordinates
                .get_mut(budget.axis)
                .ok_or("path-risk axis outside information state")? = *resource;
        }
        self.condition(state, &next, delivered)
    }
    pub fn check_received(
        &self,
        state: &EngineState,
        information: &qvi::State,
        delivered: &Delivered,
    ) -> Result<()> {
        self.model.probabilities(information)?;
        if self.binding.mode_signatures.get(information.mode)
            != Some(&self.execution_signature(state)?)
        {
            return Err("continuous mode differs from authoritative execution state".into());
        }
        let offset = self.model.hidden_states - 1;
        for (i, observed) in self.observed(state, delivered)?.into_iter().enumerate() {
            if let Some(observed) = observed
                && information.coordinates[offset + i] != observed
            {
                return Err(
                    "received feature outside joint reset/continuous observation support".into(),
                );
            }
        }
        Ok(())
    }
    pub fn propose(
        &mut self,
        state: &EngineState,
        delivered: &Delivered,
        now_ns: u64,
    ) -> Result<Proposal> {
        if now_ns >= self.expires_ns || (now_ns as f64 / 1e9 - delivered.time).abs() > 1e-9 {
            return Err("expired continuous policy or clock mismatch".into());
        }
        let information = self.information_state(state, delivered)?;
        // D2 修复：制品语义身份不得随缓存命中/未命中计数而变化。对缓存置空
        // 后的不可变快照做指纹，使 lookup/insert 无副作用，冷/热缓存与
        // 禁用缓存产生完全一致的制品身份和安全结论。
        let identity = Self {
            value_cache: None,
            ..self.clone()
        };
        let artifact_hash = controller::fingerprint(&identity)?;
        let cached = self.value_cache.as_mut().and_then(|cache| {
            cache
                .lookup(
                    &artifact_hash,
                    information.mode,
                    delivered.time,
                    &self.value.domain,
                    &information,
                )
                .ok()
                .flatten()
        });
        let decision = if let Some(entry) = cached {
            qvi::Decision {
                time: delivered.time,
                state: information.clone(),
                choice: entry.choice,
                value: entry.value,
                continuation_value: entry.continuation_value,
                next_review: entry.next_review,
                advantage: None,
                epsilon_a: None,
            }
        } else {
            let decision = self.value.decide(
                &self.model,
                delivered.time,
                &information,
                self.maximum_review_seconds,
            )?;
            if let Some(cache) = &mut self.value_cache {
                // The local decision operator supplies no separate operator-error
                // certificate. The artifact's error contract remains authoritative.
                let entry = value_cache::CacheEntry {
                    time: delivered.time,
                    mode: information.mode,
                    coordinates: information
                        .coordinates
                        .iter()
                        .map(|c| c.to_bits())
                        .collect(),
                    choice: decision.choice.clone(),
                    value: decision.value,
                    continuation_value: decision.continuation_value,
                    operator_error_money: None,
                    next_review: decision.next_review,
                };
                let _ = cache.insert(
                    &artifact_hash,
                    information.mode,
                    delivered.time,
                    &self.value.domain,
                    &information,
                    entry,
                );
            }
            decision
        };
        // D1 修复：缓存命中/未命中必须走同一最终风控门，命中不得提前绕过
        // increases_risk、mark/health 同步与 contract_hash 检查。
        let plan = match &decision.choice {
            qvi::Choice::Wait(id) | qvi::Choice::Intervene(id) => match &self.execution {
                Some(execution) => execution
                    .instantiate(information.mode, id, &information, state)?
                    .unwrap_or(self.model.plan(information.mode, id)?),
                None => self.model.plan(information.mode, id)?,
            },
            qvi::Choice::Boundary | qvi::Choice::Terminal => {
                return Err("resolved boundary requires session exit lifecycle".into());
            }
        };
        // Admission is identical for a cache hit, a miss, or disabled cache.
        let increases_risk = plan.commands.iter().any(|c| {
            matches!(
                c.action,
                super::control::Action::Post { .. } | super::control::Action::Amend { .. }
            )
        });
        if increases_risk
            && (self.model.risk_budgets.is_empty()
                || self.has_unknown_value_error()
                || self.contract_hash.as_ref()
                    != Some(&controller::fingerprint(&state.config.contract)?))
        {
            return Err(
                "new risk requires identified value errors and delegated path-risk state".into(),
            );
        }
        if increases_risk
            && !state
                .official_mark
                .as_ref()
                .zip(state.health.as_ref())
                .is_some_and(|(m, h)| m.price_atoms == h.mark_price)
        {
            return Err("model mark and account risk valuation are not synchronized".into());
        }
        let health = state
            .health
            .as_ref()
            .ok_or("account reconciliation missing")?;
        Ok(Proposal {
            identity: self.model.identity.clone(),
            artifact_hash,
            engine_sequence: state.sequence,
            information_sequence: state.sequence,
            account_version: health.facts_version,
            now_ns,
            expires_ns: self.expires_ns,
            decision,
            plan,
        })
    }
    pub fn unknown_value_errors(&self) -> Vec<&'static str> {
        let e = &self.value.error;
        [
            ("interpolation", e.interpolation),
            ("time_discretization", e.time_discretization),
            ("state_truncation", e.state_truncation),
            ("action_restriction", e.action_restriction),
            ("belief_compression", e.belief_compression),
            ("statistical", e.statistical),
            ("structural", e.structural),
        ]
        .into_iter()
        .filter_map(|(name, value)| value.is_none().then_some(name))
        .collect()
    }
    pub fn has_unknown_value_error(&self) -> bool {
        !self.unknown_value_errors().is_empty()
    }
    pub fn validate(&self) -> Result<()> {
        self.model.validate()?;
        if self.model.execution_hash
            != self
                .execution
                .as_ref()
                .map(controller::fingerprint)
                .transpose()?
        {
            return Err("execution template and continuation kernel identities differ".into());
        }
        if self
            .contract_hash
            .as_ref()
            .is_some_and(|h| h.len() != 64 || !h.bytes().all(|v| v.is_ascii_hexdigit()))
        {
            return Err("invalid artifact money-contract identity".into());
        }
        let e = &self.value.error;
        // D7：离线 artifact 可标记未知（None），但已给出的项必须有效。
        for (name, value) in [
            ("interpolation", e.interpolation),
            ("time_discretization", e.time_discretization),
            ("state_truncation", e.state_truncation),
            ("action_restriction", e.action_restriction),
            ("belief_compression", e.belief_compression),
            ("statistical", e.statistical),
            ("structural", e.structural),
        ] {
            if let Some(v) = value {
                let invalid = !v.is_finite() || v < 0.0;
                if invalid {
                    return Err(format!("invalid error certificate: {name}"));
                }
            }
        }
        if self.value.model_version != self.model.version()?
            || self.binding.mode_signatures.len() != self.model.modes.len()
            || self.binding.features.len() + self.model.hidden_states - 1 != self.model.dimension
        {
            return Err("stale continuous model/value/binding".into());
        }
        let nodes = self.value.domain.size()?;
        if self.value.domain.modes != self.model.modes.len()
            || self.value.domain.axes.len() != self.model.dimension
            || self.value.domain.simplex_prefix != self.model.hidden_states - 1
            || self.value.slices.is_empty()
            || self.value.slices.windows(2).any(|s| s[0].time <= s[1].time)
            || self.value.slices.iter().any(|s| {
                !s.time.is_finite()
                    || s.value.len() != nodes
                    || s.supported.len() != nodes
                    || s.policy.len() != nodes
                    || s.value.iter().any(|v| !v.is_finite())
            })
        {
            return Err("invalid continuous value artifact support".into());
        }
        if !self.binding.observation.is_empty()
            && self.binding.observation.len() != self.binding.features.len()
        {
            return Err("feature observation contract dimension mismatch".into());
        }
        for (feature, rule) in self.binding.features.iter().zip(&self.binding.observation) {
            let unobserved = matches!(
                feature,
                Feature::ObservedMemory { .. }
                    | Feature::RemainingRequests
                    | Feature::RiskBudget { .. }
            );
            let invalid = match rule {
                FeatureObservation::Predicted { tolerance } => {
                    !tolerance.is_finite() || *tolerance < 0.0
                }
                FeatureObservation::Conditioned => unobserved,
            };
            if invalid {
                return Err("invalid feature observation contract".into());
            }
        }
        for (i, budget) in self.model.risk_budgets.iter().enumerate() {
            match self
                .binding
                .features
                .get(budget.axis - (self.model.hidden_states - 1))
            {
                Some(Feature::RiskBudget { index }) if *index == i => {}
                _ => return Err("path-risk axis is not bound to its persistent resource".into()),
            }
        }
        Ok(())
    }
}
