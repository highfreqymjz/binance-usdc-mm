//! Versioned product/account inputs. Neither exchange names nor wire enums
//! select a strategy. Rules must be supplied by the outer venue adapter.
use crate::{
    Result, Units,
    engine::State,
    input::Fact,
    joint::{
        belief_qvi::Propagation, compile::Program, control::Delivered, controller::Identity,
        market::OrderKey, qvi, qvi_runtime::Artifact,
    },
    orders::Pending,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use trading_types::rules::LimitRules;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Capabilities {
    pub post_only: bool,
    pub cancel: bool,
    pub amend_loses_priority: bool,
    pub reduce_only_limit: bool,
    pub reduce_only_market: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Contract {
    pub identity: Identity,
    pub limits: LimitRules,
    pub market_limits: Option<LimitRules>,
    /// Base units per quantity unit; exact rational contract multiplier.
    pub multiplier_numerator: i128,
    pub multiplier_denominator: i128,
    pub money_decimals: u8,
    pub capabilities: Capabilities,
    pub initial_margin_numerator: i128,
    pub initial_margin_denominator: i128,
    pub maintenance: Vec<crate::risk::Bracket>,
    /// Conservative account/rule supplied exit + fee reserve per notional.
    pub exit_reserve_numerator: i128,
    pub exit_reserve_denominator: i128,
    /// 版本化费率表，绑定产品/账户、来源、有效期与费用舍入。
    pub fee_schedule: Option<FeeSchedule>,
}
impl Contract {
    pub fn validate(&self) -> Result<()> {
        self.identity.validate()?;
        self.limits.validate()?;
        if self.identity.instrument != self.limits.symbol
            || self.identity.rules_version != self.limits.version
            || self.multiplier_numerator <= 0
            || self.multiplier_denominator <= 0
            || self.money_decimals > 18
            || self.initial_margin_numerator <= 0
            || self.initial_margin_denominator <= 0
            || self.exit_reserve_numerator < 0
            || self.exit_reserve_denominator <= 0
        {
            return Err("invalid exact linear-contract/account rules".into());
        }
        if let Some(rules) = &self.market_limits {
            rules.validate()?;
            if rules.symbol != self.limits.symbol
                || rules.version != self.limits.version
                || serde_json::to_value(&rules.units).map_err(|e| e.to_string())?
                    != serde_json::to_value(&self.limits.units).map_err(|e| e.to_string())?
            {
                return Err("market rule identity or unit mismatch".into());
            }
        }
        if self.capabilities.reduce_only_market && self.market_limits.is_none() {
            return Err("missing market-order constraints".into());
        }
        self.notional_multiplier()?;
        crate::risk::maintenance(0, &self.maintenance)?;
        Ok(())
    }
    pub fn units(&self) -> &Units {
        &self.limits.units
    }
    pub fn notional_multiplier(&self) -> Result<i128> {
        let scale =
            u32::from(self.units().price_decimals) + u32::from(self.units().quantity_decimals);
        if self.money_decimals > 18
            || self.multiplier_numerator <= 0
            || self.multiplier_denominator <= 0
        {
            return Err("invalid contract multiplier".into());
        }
        let (numerator, denominator) = if u32::from(self.money_decimals) >= scale {
            (
                self.multiplier_numerator
                    .checked_mul(
                        10_i128
                            .checked_pow(u32::from(self.money_decimals) - scale)
                            .ok_or("scale overflow")?,
                    )
                    .ok_or("multiplier overflow")?,
                self.multiplier_denominator,
            )
        } else {
            (
                self.multiplier_numerator,
                self.multiplier_denominator
                    .checked_mul(
                        10_i128
                            .checked_pow(scale - u32::from(self.money_decimals))
                            .ok_or("scale overflow")?,
                    )
                    .ok_or("multiplier overflow")?,
            )
        };
        if numerator % denominator != 0 || numerator / denominator <= 0 {
            return Err("money scale cannot exactly represent contract notional".into());
        }
        Ok(numerator / denominator)
    }
    pub fn notional(&self, price: i64, quantity: i64) -> Result<i128> {
        if price <= 0 || quantity < 0 {
            return Err("invalid notional operands".into());
        }
        i128::from(price)
            .checked_mul(i128::from(quantity))
            .and_then(|n| n.checked_mul(self.notional_multiplier().ok()?))
            .ok_or_else(|| "notional overflow".into())
    }
    pub fn required_margin(&self, notional: i128) -> Result<i128> {
        let initial = ratio_ceil(
            notional,
            self.initial_margin_numerator,
            self.initial_margin_denominator,
        )?;
        let maintenance = crate::risk::maintenance(notional, &self.maintenance)?;
        initial
            .max(maintenance)
            .checked_add(ratio_ceil(
                notional,
                self.exit_reserve_numerator,
                self.exit_reserve_denominator,
            )?)
            .ok_or_else(|| "margin reserve overflow".into())
    }
}
pub fn ratio_ceil(value: i128, numerator: i128, denominator: i128) -> Result<i128> {
    if value < 0 || numerator < 0 || denominator <= 0 {
        return Err("invalid exact rate".into());
    }
    let product = value.checked_mul(numerator).ok_or("rate overflow")?;
    (product / denominator)
        .checked_add(i128::from(product % denominator != 0))
        .ok_or_else(|| "rate rounding overflow".into())
}

/// 版本化交易所费率表，绑定产品/账户、来源、有效期与费用舍入。
/// 到期/规则冲突时禁止据此新增风险，取消与安全退出继续可用。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeeSchedule {
    /// 交易所标识。
    pub venue: String,
    /// 产品标识，与合约 instrument 一致。
    pub instrument: String,
    /// 账户标识，与合约 account 一致。
    pub account: String,
    /// 费率来源：交易所公开表、私有查询或内部核对。
    pub source: String,
    /// 版本号，随交易所费率变更递增。
    pub version: u64,
    /// 生效时间戳（ms，单调时钟/服务器时间）。
    pub effective_ms: u64,
    /// 过期时间戳（ms），None 表示无固定过期，到期后禁止据此新增风险。
    pub expires_ms: Option<u64>,
    /// Maker 费率（bp，基点）。
    pub maker_fee_bp: i64,
    /// Taker 费率（bp，基点）。
    pub taker_fee_bp: i64,
    /// 计费币种。
    pub fee_currency: String,
    /// 该费率表是否可用于新增风险。
    pub eligible: bool,
    /// 费用舍入精度（小数位数）。
    pub rounding_scale: u8,
}
impl FeeSchedule {
    pub fn validate(&self) -> Result<()> {
        if self.venue.is_empty()
            || self.instrument.is_empty()
            || self.account.is_empty()
            || self.source.is_empty()
            || self.version == 0
            || self.effective_ms == 0
            || self.fee_currency.is_empty()
            || self.rounding_scale > 18
        {
            return Err("incomplete fee schedule".into());
        }
        if let Some(expires) = self.expires_ms
            && expires <= self.effective_ms
        {
            return Err("fee schedule expiry precedes effective time".into());
        }
        // Maker fees are signed: negative maker fee is a rebate paid to the
        // venue's counterparty; taker fees are non-negative charges.
        if !(-10_000..=10_000).contains(&self.maker_fee_bp)
            || !(0..=10_000).contains(&self.taker_fee_bp)
        {
            return Err("fee rate outside supported basis-point domain".into());
        }
        Ok(())
    }
    /// 判断在给定时间是否仍然生效且可用于新增风险。
    pub fn usable_at(&self, now_ms: u64) -> bool {
        self.eligible && now_ms >= self.effective_ms && self.expires_ms.is_none_or(|e| now_ms < e)
    }
}

/// 可观测域：应用到已提交 canonical 状态前的准入检查，与计算边界。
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
    /// state before any observation label is emitted.
    pub fn check(&self, state: &State) -> Result<()> {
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

/// 已发布批次签名命名完整的接收批次（包含重复性），而非将每个事实视为独立似然。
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

/// 已发布模型制品：绑定交易所、产品、市场、校准窗口、特征/schema、规则与模型版本；
/// Proposal 通过同一安全和持久门。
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
    /// Absent: any outage, including restart, latches ModelFault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<ModelRecovery>,
}
/// Released rewarm contract. Every prior (start, outage, restart) is followed by
/// `warmup_ns` of filtering without decisions; resting orders are cancelled
/// while the model cannot decide.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRecovery {
    pub warmup_ns: u64,
    /// Outages allowed per WAL; the next one latches ModelFault.
    pub maximum_rewarms: u64,
    /// Lifetime of cancel intents prepared while the model cannot decide.
    pub cancel_ttl_ns: u64,
}
impl ModelRelease {
    pub fn validate(&self) -> Result<()> {
        self.artifact.validate()?;
        self.support.validate()?;
        if self.schema_version != 1
            || self.artifact_hash != crate::joint::controller::fingerprint(&self.artifact)?
            || self.artifact.contract_hash.is_none()
            || self.maximum_market_age_ns == 0
            || self.prior_evidence_hash.len() != 64
            || !self
                .prior_evidence_hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            || self.batch_labels.is_empty()
            || self.initial_flow.is_empty()
            || self
                .recovery
                .as_ref()
                .is_some_and(|r| r.warmup_ns == 0 || r.maximum_rewarms == 0 || r.cancel_ttl_ns == 0)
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

/// Offline compile-and-pack request. Required evidence/support inputs are never
/// synthesized by the live service; missing fields fail deserialization.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseBuild {
    pub program: Program,
    pub initial: qvi::State,
    pub prior_evidence_hash: String,
    pub risk_resources: Vec<f64>,
    pub support: SupportDomain,
    pub batch_labels: BTreeMap<String, Option<String>>,
    pub initial_flow: String,
    pub maximum_market_age_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<ModelRecovery>,
}
impl ReleaseBuild {
    pub fn build(self) -> Result<ModelRelease> {
        if self.program.contract.is_none() {
            return Err("release requires explicit contract and units".into());
        }
        let artifact = self.program.compile()?.artifact;
        let release = ModelRelease {
            schema_version: 1,
            artifact_hash: crate::joint::controller::fingerprint(&artifact)?,
            artifact,
            initial: self.initial,
            prior_evidence_hash: self.prior_evidence_hash,
            risk_resources: self.risk_resources,
            support: self.support,
            batch_labels: self.batch_labels,
            initial_flow: self.initial_flow,
            maximum_market_age_ns: self.maximum_market_age_ns,
            recovery: self.recovery,
        };
        release.validate()?;
        Ok(release)
    }
}

/// 将已提交 canonical 状态投影为观测向量。仅读取单一 core Book/账户状态，不复制第二本盘口；
/// mark 与 reference/index 分开；ticker 不替代盘口真相。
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
        let unacknowledged = matches!(o.order.pending, Pending::Place | Pending::UnknownPlace);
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
            d.terminal_orders.insert(OrderKey {
                id: *id,
                generation: o.generation,
            });
        }
    }
    Ok(d)
}
