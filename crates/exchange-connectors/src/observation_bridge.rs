//! Stateless projection of the committed canonical state. No shadow order book,
//! venue wire parsing, model training or invented latent events live here.
use crate::Result;
use mm_core::{
    engine::State,
    input::Fact,
    joint::{belief_qvi::Propagation, control::Delivered, qvi, qvi_runtime::Artifact},
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SupportDomain {
    pub minimum_spread_ticks: i64,
    pub maximum_spread_ticks: i64,
    pub maximum_order_lots: i64,
    pub maximum_inventory_lots: i64,
    pub minimum_reference: i64,
    pub maximum_reference: i64,
    pub minimum_official_mark: i64,
    pub maximum_official_mark: i64,
    pub max_step_seconds: f64,
    pub max_steps: usize,
    pub tolerance: f64,
    /// Settlement-currency budget for the observation projection only.
    pub maximum_money_projection_error: f64,
}
impl Default for SupportDomain {
    fn default() -> Self {
        Self {
            minimum_spread_ticks: 1,
            maximum_spread_ticks: i64::MAX,
            maximum_order_lots: i64::MAX,
            maximum_inventory_lots: i64::MAX,
            minimum_reference: 1,
            maximum_reference: i64::MAX,
            minimum_official_mark: 1,
            maximum_official_mark: i64::MAX,
            max_step_seconds: 0.01,
            max_steps: 100,
            tolerance: 1e-6,
            maximum_money_projection_error: 1e-9,
        }
    }
}
impl SupportDomain {
    pub fn validate(&self) -> Result<()> {
        if self.minimum_spread_ticks <= 0
            || self.maximum_spread_ticks < self.minimum_spread_ticks
            || self.maximum_order_lots <= 0
            || self.maximum_inventory_lots < 0
            || self.minimum_reference <= 0
            || self.maximum_reference < self.minimum_reference
            || self.minimum_official_mark <= 0
            || self.maximum_official_mark < self.minimum_official_mark
            || !self.max_step_seconds.is_finite()
            || self.max_step_seconds <= 0.
            || self.max_steps == 0
            || !self.tolerance.is_finite()
            || self.tolerance <= 0.
            || !self.maximum_money_projection_error.is_finite()
            || self.maximum_money_projection_error < 0.
        {
            return Err("invalid calibrated observation support".into());
        }
        Ok(())
    }
    pub fn propagation(&self) -> Propagation {
        Propagation {
            maximum_step: self.max_step_seconds,
            maximum_steps: self.max_steps,
            tolerance: self.tolerance,
        }
    }
    /// Reusable support-domain admission check. Applied to the committed canonical
    /// state before any observation label is emitted; duplicate of inline checks
    // in `delivered` is intentional so the check can be invoked independently.
    pub fn check(&self, state: &mm_core::engine::State) -> Result<()> {
        let units = state.config.contract.units();
        let tick = units.tick;
        let lot = units.lot;
        let bid = state
            .book
            .bids
            .last_key_value()
            .ok_or("canonical bid missing")?
            .0;
        let ask = state
            .book
            .asks
            .first_key_value()
            .ok_or("canonical ask missing")?
            .0;
        let spread = (*ask)
            .checked_sub(*bid)
            .ok_or("spread arithmetic overflow")?
            / tick;
        if spread < self.minimum_spread_ticks || spread > self.maximum_spread_ticks {
            return Err("spread outside released support".into());
        }
        let reference = state
            .reference_price
            .as_ref()
            .ok_or("reference price evidence missing")?;
        if reference.price_atoms < self.minimum_reference
            || reference.price_atoms > self.maximum_reference
        {
            return Err("reference price outside released support".into());
        }
        let mark = state
            .official_mark
            .as_ref()
            .ok_or("official mark evidence missing")?;
        if mark.price_atoms < self.minimum_official_mark
            || mark.price_atoms > self.maximum_official_mark
        {
            return Err("official mark outside released support".into());
        }
        if state.ledger.position % lot != 0
            || (state.ledger.position / lot).abs() > self.maximum_inventory_lots
        {
            return Err("inventory outside released support".into());
        }
        for o in state.orders.values() {
            if o.order.total % lot != 0
                || o.order.filled % lot != 0
                || o.order.total / lot > self.maximum_order_lots
            {
                return Err("order outside released quantity support".into());
            }
        }
        Ok(())
    }
}

/// A released batch signature names the complete received batch (including
/// multiplicity), not each fact treated as independent likelihood evidence.
pub fn batch_signature(facts: &[Fact]) -> String {
    let mut names: Vec<&str> = facts
        .iter()
        .map(|f| match f {
            Fact::OfficialMark(_) => "mark",
            Fact::ReferencePrice(_) => "reference",
            Fact::PublicTrade(_) => "trade",
            Fact::Ticker(_) => "ticker",
            Fact::BookSnapshot(_) => "book_snapshot",
            Fact::BookDelta(_) => "book_delta",
            Fact::BookInvalid(_) => "book_invalid",
            Fact::Fill { .. } => "fill",
            Fact::Receipt(_) => "receipt",
            Fact::Cash { .. } => "cash",
            Fact::Health(_) => "health",
            Fact::SystemHealth(_) => "system_health",
            Fact::RequestCounters { .. } => "request_counters",
            Fact::Deadman { .. } => "deadman",
        })
        .collect();
    names.sort_unstable();
    names.join("+")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRelease {
    pub schema_version: u32,
    pub artifact: Artifact,
    pub artifact_hash: String,
    pub initial: qvi::State,
    pub prior_evidence_hash: String,
    pub risk_resources: Vec<f64>,
    pub support: SupportDomain,
    /// Each supported complete batch signature maps to a label in the released
    /// observation law. None explicitly denotes deterministic side evidence.
    pub batch_labels: BTreeMap<String, Option<String>>,
    pub initial_flow: String,
    /// Bounds age of both index/reference and executable canonical depth.
    pub maximum_market_age_ns: u64,
}
impl ModelRelease {
    pub fn validate(&self) -> Result<()> {
        self.artifact.validate()?;
        self.support.validate()?;
        if self.schema_version != 1
            || self.artifact_hash != mm_core::joint::controller::fingerprint(&self.artifact)?
            || self.artifact.contract_hash.is_none()
            || self.maximum_market_age_ns == 0
            || self.prior_evidence_hash.len() != 64
            || !self
                .prior_evidence_hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            || self.batch_labels.is_empty()
            || self.initial_flow.is_empty()
        {
            return Err("incomplete or incompatible fixed model release".into());
        }
        self.artifact.model.probabilities(&self.initial)?;
        self.artifact.value.domain.weights(&self.initial)?;
        if self.risk_resources.len() != self.artifact.model.risk_budgets.len() {
            return Err("release risk resource dimension mismatch".into());
        }
        for (resource, budget) in self
            .risk_resources
            .iter()
            .zip(&self.artifact.model.risk_budgets)
        {
            if !resource.is_finite()
                || *resource < budget.minimum
                || *resource > budget.maximum
                || self.initial.coordinates.get(budget.axis) != Some(resource)
            {
                return Err("release initial path-risk resource mismatch".into());
            }
        }
        for (signature, label) in &self.batch_labels {
            if label.is_none()
                && !signature
                    .split('+')
                    .all(|kind| matches!(kind, "health" | "request_counters" | "deadman" | ""))
            {
                return Err(
                    "stochastic market/account batch requires its released likelihood label".into(),
                );
            }
        }
        for mode in &self.artifact.model.modes {
            let flow = mode
                .flows
                .iter()
                .find(|f| f.id == self.initial_flow)
                .ok_or("release initial flow missing in a mode")?;
            for label in self.batch_labels.values().flatten() {
                if !flow
                    .observations
                    .iter()
                    .chain(flow.scheduled.iter().flat_map(|s| &s.observations))
                    .any(|o| &o.label == label)
                {
                    return Err("release batch label absent from observation law".into());
                }
            }
        }
        Ok(())
    }
}

pub fn delivered(
    state: &State,
    now_ns: u64,
    support: &SupportDomain,
    maximum_market_age_ns: u64,
) -> Result<Delivered> {
    let units = state.config.contract.units();
    let book_invalid = match &state.system_health {
        Some(h) => !h.book.is_usable(state.clock_ns),
        None => state.book.invalid.is_some(),
    } || state.book.invalid.is_some();
    if book_invalid || state.book.coverage.is_none() || now_ns < state.clock_ns {
        return Err("canonical market state unavailable".into());
    }
    let reference = state
        .reference_price
        .as_ref()
        .ok_or("independent index/reference evidence missing")?;
    let mark = state
        .official_mark
        .as_ref()
        .ok_or("official mark evidence missing")?;
    for received in [state.book.receive_ns, reference.receive_ns, mark.receive_ns] {
        if received > now_ns || now_ns - received > maximum_market_age_ns {
            return Err("canonical market evidence outside release freshness".into());
        }
    }
    let tick = units.tick;
    let lot = units.lot;
    let bid = *state
        .book
        .bids
        .last_key_value()
        .ok_or("canonical bid missing")?
        .0;
    let ask = *state
        .book
        .asks
        .first_key_value()
        .ok_or("canonical ask missing")?
        .0;
    let spread = ask.checked_sub(bid).ok_or("spread arithmetic overflow")? / tick;
    if spread < support.minimum_spread_ticks
        || spread > support.maximum_spread_ticks
        || reference.price_atoms < support.minimum_reference
        || reference.price_atoms > support.maximum_reference
        || mark.price_atoms < support.minimum_official_mark
        || mark.price_atoms > support.maximum_official_mark
        || state.ledger.position % lot != 0
        || state.ledger.position / lot == i64::MIN
        || (state.ledger.position / lot).abs() > support.maximum_inventory_lots
    {
        return Err("canonical observation outside released support".into());
    }
    let levels = |book: &BTreeMap<i64, i64>| -> Result<BTreeMap<i64, i64>> {
        book.iter()
            .map(|(p, q)| {
                if p % tick != 0 || q % lot != 0 {
                    return Err("nonintegral canonical model units".into());
                }
                Ok((p / tick, q / lot))
            })
            .collect()
    };
    // Integer ledger remains authoritative. Bound both integer conversion and
    // floating division roundoff before exposing a scalar to the controller.
    let cash = state.ledger.cash_product_atoms as f64
        / 10_f64.powi(i32::from(state.config.contract.money_decimals));
    let projection_error = cash.abs() * f64::EPSILON * 2.;
    if !cash.is_finite()
        || !projection_error.is_finite()
        || projection_error > support.maximum_money_projection_error
    {
        return Err("cash projection exceeds released numerical error budget".into());
    }
    let mut d = Delivered {
        time: now_ns as f64 / 1e9,
        bids: levels(&state.book.bids)?,
        asks: levels(&state.book.asks)?,
        reference: reference.price_atoms as f64 / tick as f64,
        inventory: state.ledger.position / lot,
        cash,
        remaining: BTreeMap::new(),
        acknowledged: BTreeSet::new(),
        cumulative_fills: BTreeMap::new(),
        order_generations: BTreeMap::new(),
        terminal_orders: BTreeSet::new(),
        market_source_time: state.book.receive_ns as f64 / 1e9,
    };
    for (id, o) in &state.orders {
        if o.order.total % lot != 0
            || o.order.filled % lot != 0
            || o.order.total / lot > support.maximum_order_lots
        {
            return Err("canonical order outside released quantity support".into());
        }
        let unacknowledged = matches!(
            o.order.pending,
            mm_core::orders::Pending::Place | mm_core::orders::Pending::UnknownPlace
        );
        d.remaining.insert(
            *id,
            if o.order.terminal || unacknowledged {
                0
            } else {
                (o.order.total - o.order.filled) / lot
            },
        );
        if !unacknowledged {
            d.acknowledged.insert(*id);
        }
        d.cumulative_fills.insert(*id, o.order.filled / lot);
        d.order_generations.insert(*id, o.generation);
        if o.order.terminal {
            d.terminal_orders.insert(mm_core::joint::market::OrderKey {
                id: *id,
                generation: o.generation,
            });
        }
    }
    Ok(d)
}

/// Offline compile-and-pack request. Required evidence/support inputs are never
/// synthesized by the live service; missing fields fail deserialization.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseBuild {
    pub program: mm_core::joint::compile::Program,
    pub initial: qvi::State,
    pub prior_evidence_hash: String,
    pub risk_resources: Vec<f64>,
    pub support: SupportDomain,
    pub batch_labels: BTreeMap<String, Option<String>>,
    pub initial_flow: String,
    pub maximum_market_age_ns: u64,
}
impl ReleaseBuild {
    pub fn build(self) -> Result<ModelRelease> {
        if self.program.contract.is_none() {
            return Err("release requires explicit contract and units".into());
        }
        let artifact = self.program.compile()?.artifact;
        let release = ModelRelease {
            schema_version: 1,
            artifact_hash: mm_core::joint::controller::fingerprint(&artifact)?,
            artifact,
            initial: self.initial,
            prior_evidence_hash: self.prior_evidence_hash,
            risk_resources: self.risk_resources,
            support: self.support,
            batch_labels: self.batch_labels,
            initial_flow: self.initial_flow,
            maximum_market_age_ns: self.maximum_market_age_ns,
        };
        release.validate()?;
        Ok(release)
    }
}
