//! Versioned product/account inputs. Neither exchange names nor wire enums
//! select a strategy. Rules must be supplied by the outer venue adapter.
use crate::rules::LimitRules;
use crate::{
    Result, Units,
    engine::State,
    input::Fact,
    joint::{
        belief_qvi::Propagation, compile::Program, control::Delivered, controller::Identity,
        market::OrderKey, qvi_runtime::Artifact,
    },
    orders::Pending,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

mod joint_support;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    pub post_only: bool,
    pub cancel: bool,
    pub amend_loses_priority: bool,
    pub reduce_only_limit: bool,
    pub reduce_only_market: bool,
}
/// The account's exchange-side operating policy: a fixed leverage chosen
/// by the operator, isolated margin, one-way positions and no automatic
/// margin top-up. It sets the venue's initial-margin rate and nothing
/// else: order sizes, quote levels, inventory and capital use are decided
/// by the joint value. The account is read and checked against it; a
/// mismatch stops new risk and no request changes the account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AccountPolicy {
    pub leverage: u32,
    pub margin_mode: MarginMode,
    pub position_mode: PositionMode,
    pub auto_add_margin: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarginMode {
    Isolated,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PositionMode {
    OneWay,
}
impl AccountPolicy {
    pub fn validate(&self) -> Result<()> {
        if self.leverage == 0 {
            return Err("account policy leverage must be positive".into());
        }
        if self.auto_add_margin {
            return Err("account policy must disable automatic margin top-up".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Contract {
    pub identity: Identity,
    pub limits: LimitRules,
    pub market_limits: Option<LimitRules>,
    /// Base units per quantity unit; exact rational contract multiplier.
    pub multiplier_numerator: i128,
    pub multiplier_denominator: i128,
    pub money_decimals: u8,
    pub capabilities: Capabilities,
    /// The one source of the account's leverage, margin and position
    /// modes; the initial-margin rate is derived from it
    /// (`Contract::initial_margin_rate`), never configured separately.
    pub account_policy: AccountPolicy,
    pub maintenance: Vec<crate::risk::Bracket>,
    /// Conservative account/rule supplied exit + fee reserve per notional.
    pub exit_reserve_numerator: i128,
    pub exit_reserve_denominator: i128,
    /// 版本化费率表，绑定产品/账户、来源、有效期与费用舍入。
    pub fee_schedule: Option<FeeSchedule>,
    /// The venue's price band around the official mark (Binance
    /// `PERCENT_PRICE`), checked by the kernel before a post or amend is
    /// sent (`engine::PriceBandGate`). `None` where the venue has none
    /// a venue); then it is not serialized, so contracts without it keep
    /// their fingerprints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_band: Option<crate::rules::PriceBand>,
}
impl Contract {
    /// Initial-margin rate 1/leverage of the account policy, as an exact
    /// (numerator, denominator).
    pub fn initial_margin_rate(&self) -> (i128, i128) {
        (1, i128::from(self.account_policy.leverage))
    }
    pub fn validate(&self) -> Result<()> {
        self.identity.validate()?;
        self.limits.validate()?;
        if self.identity.instrument != self.limits.symbol
            || self.identity.rules_version != self.limits.version
            || self.multiplier_numerator <= 0
            || self.multiplier_denominator <= 0
            || self.money_decimals > 18
            || self.exit_reserve_numerator < 0
            || self.exit_reserve_denominator <= 0
        {
            return Err("invalid exact linear-contract/account rules".into());
        }
        self.account_policy.validate()?;
        if let Some(rules) = &self.market_limits {
            rules.validate()?;
            if rules.symbol != self.limits.symbol
                || rules.version != self.limits.version
                || serde_json::to_value(rules.units).map_err(|e| e.to_string())?
                    != serde_json::to_value(self.limits.units).map_err(|e| e.to_string())?
            {
                return Err("market rule identity or unit mismatch".into());
            }
        }
        if self.capabilities.reduce_only_market && self.market_limits.is_none() {
            return Err("missing market-order constraints".into());
        }
        self.notional_multiplier()?;
        if let Some(band) = &self.price_band {
            band.validate()?;
        }
        if !self.maintenance.is_empty() || self.capabilities.post_only || self.capabilities.cancel
            || self.capabilities.amend_loses_priority || self.capabilities.reduce_only_limit
            || self.capabilities.reduce_only_market
        {
            crate::risk::maintenance(0, &self.maintenance)?;
        }
        if let Some(fees) = &self.fee_schedule {
            fees.validate()?;
            // Fees are booked in settlement currency; a schedule charged in
            // another asset cannot be netted against this contract's wealth.
            if fees.venue != self.identity.venue
                || fees.instrument != self.identity.instrument
                || fees.account != self.identity.account
                || fees.fee_currency != self.identity.settlement_currency
            {
                return Err("fee schedule identity does not match contract".into());
            }
        }
        Ok(())
    }
    /// Startup gate for any deployment that may hold orders or inventory:
    /// it must be able to cancel and to send at least one reduce-only form.
    /// Offline replay and observation-only configurations do not call this.
    pub fn validate_safe_exit(&self) -> Result<()> {
        self.validate()?;
        if !self.capabilities.cancel {
            return Err("contract lacks the cancel capability required to exit".into());
        }
        if !self.capabilities.reduce_only_limit
            && !(self.capabilities.reduce_only_market && self.market_limits.is_some())
        {
            return Err("contract lacks a usable reduce-only exit (limit or market)".into());
        }
        Ok(())
    }
    pub fn units(&self) -> &Units {
        &self.limits.units
    }
    /// Rule and fee updates may change order admission while leaving booked
    /// prices, quantities, cash and notionals in the same units.
    pub fn same_accounting_basis(&self, other: &Self) -> Result<bool> {
        Ok(self.identity.venue == other.identity.venue
            && self.identity.account == other.identity.account
            && self.identity.instrument == other.identity.instrument
            && self.identity.settlement_currency == other.identity.settlement_currency
            && self.units().price_decimals == other.units().price_decimals
            && self.units().quantity_decimals == other.units().quantity_decimals
            && self.money_decimals == other.money_decimals
            && self.notional_multiplier()? == other.notional_multiplier()?)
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
    /// Bound fees even if every remaining quantity atom executes separately.
    /// Round each atom at the venue fee precision, then convert the total
    /// upward to account money atoms. A rebate cannot fund an open order.
    pub(crate) fn execution_fee_reserve(
        &self, price: i64, quantity: i64, taker: bool, now_ns: u64,
    ) -> Result<i128> {
        let fees = self.fee_schedule.as_ref()
            .filter(|fees| fees.usable_at(now_ns / 1_000_000))
            .ok_or("missing eligible execution fee schedule")?;
        let rate = if taker { fees.taker_fee_millibp } else { fees.maker_fee_millibp };
        self.execution_fee_magnitude_upper(price, quantity, rate.max(0), fees.rounding_scale)
    }

    /// Bound the magnitude of a charge or rebate without knowing how the
    /// execution was split among venue fills.
    pub(crate) fn execution_fee_magnitude_upper(
        &self, price: i64, quantity: i64, rate: i64, rounding_scale: u8,
    ) -> Result<i128> {
        let magnitude = i128::from(rate).abs();
        if magnitude == 0 || quantity == 0 {
            return Ok(0);
        }
        if quantity < 0 {
            return Err("negative outstanding fee quantity".into());
        }
        let finer = 10_i128.pow(u32::from(rounding_scale.saturating_sub(self.money_decimals)));
        let coarser = 10_i128.pow(u32::from(self.money_decimals.saturating_sub(rounding_scale)));
        let numerator = magnitude.checked_mul(finer).ok_or("execution fee scale overflow")?;
        let denominator = FEE_RATE_DENOMINATOR.checked_mul(coarser)
            .ok_or("execution fee scale overflow")?;
        let fee_units = ratio_ceil(self.notional(price, 1)?,
            numerator, denominator)?;
        let total = fee_units.checked_mul(i128::from(quantity)).ok_or("execution fee overflow")?;
        ratio_ceil(total, coarser, finer)
    }
    pub fn required_margin(&self, notional: i128) -> Result<i128> {
        let (numerator, denominator) = self.initial_margin_rate();
        let initial = ratio_ceil(notional, numerator, denominator)?;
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
impl Contract {
    /// Maintenance margin plus the exit reserve of `notional`: what the
    /// own equity of an isolated position must cover. The venue liquidates
    /// it at maintenance; the reserve pays its exit. Initial margin is
    /// capital spent to open, checked against free margin, not a floor the
    /// open position must keep.
    pub fn maintenance_and_exit(&self, notional: i128) -> Result<i128> {
        crate::risk::maintenance(notional, &self.maintenance)?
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

/// Fee rates are exact integers in units of 1/1000 bp: rate = value / 10^7.
/// 1.75 bp is 1750, -0.3 bp is -300.
pub const FEE_RATE_DENOMINATOR: i128 = 10_000_000;
const MAXIMUM_FEE_MILLIBP: i64 = 10_000_000;

/// 版本化交易所费率表，绑定产品/账户、来源、有效期与费用舍入。
/// 到期/规则冲突时禁止据此新增风险，取消与安全退出继续可用。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
    /// Maker 费率（1/1000 bp），负值为返佣。
    pub maker_fee_millibp: i64,
    /// Taker 费率（1/1000 bp）。
    pub taker_fee_millibp: i64,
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
        if !(-MAXIMUM_FEE_MILLIBP..=MAXIMUM_FEE_MILLIBP).contains(&self.maker_fee_millibp)
            || !(0..=MAXIMUM_FEE_MILLIBP).contains(&self.taker_fee_millibp)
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
/// Largest support bound a release may declare: every bound must be exactly
/// representable as an `f64` (the model's coordinates). `i64::MAX`-style
/// "unbounded" sentinels are refused.
pub const MAXIMUM_SUPPORT_BOUND: i64 = 1 << 53;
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
    /// The checks a model release adds: every bound finite in the sense of
    /// [`MAXIMUM_SUPPORT_BOUND`], order quantities inside the contract's
    /// LIMIT rules and the official mark inside its price range, and every
    /// observed price/inventory range inside the value function's axis for
    /// that feature (a state the support admits must be one the model was
    /// solved on).
    pub fn validate_release(&self, artifact: &Artifact, contract: Option<&Contract>) -> Result<()> {
        self.validate()?;
        for (name, value) in [
            ("maximum_spread_ticks", self.maximum_spread_ticks),
            ("maximum_order_lots", self.maximum_order_lots),
            ("maximum_inventory_lots", self.maximum_inventory_lots),
            ("maximum_reference", self.maximum_reference),
            ("maximum_official_mark", self.maximum_official_mark),
        ] {
            if value > MAXIMUM_SUPPORT_BOUND {
                return Err(format!("release support {name} is unbounded"));
            }
        }
        // A currently observed order can be inside support while a later
        // released proposal exceeds it. The finite action catalog is part
        // of the release contract too, so require its full order and
        // inventory range to fit inside the declared observation support.
        if let Some(catalog) = artifact
            .execution
            .as_ref()
            .and_then(|execution| execution.catalog.as_ref())
            && (catalog
                .order_lots
                .iter()
                .any(|lots| *lots > self.maximum_order_lots)
                || catalog.minimum_inventory_lots < -self.maximum_inventory_lots
                || catalog.maximum_inventory_lots > self.maximum_inventory_lots)
        {
            return Err("release support does not cover the execution catalog".into());
        }
        if let Some(contract) = contract {
            let units = contract.units();
            if self
                .maximum_order_lots
                .checked_mul(units.lot)
                .is_none_or(|q| q > contract.limits.max_quantity)
            {
                return Err("release support order size exceeds the contract maximum".into());
            }
            if contract.limits.max_price != 0
                && self.maximum_official_mark > contract.limits.max_price
                || self.minimum_official_mark < contract.limits.min_price
            {
                return Err("release support mark range outside the contract price rules".into());
            }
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
    /// state before any observation label is emitted. The quantity domain
    /// applies to current execution obligations, including unsettled reports.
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
        let inventory_lots = state.ledger.position / lot;
        if state.ledger.position % lot != 0
            || inventory_lots
                .checked_abs()
                .is_none_or(|lots| lots > self.maximum_inventory_lots)
        {
            return Err("inventory outside released support".into());
        }
        let active = state.active_orders().map(|(_, order)| order);
        let unsettled = state.unsettled_terminal_reports()
            .filter_map(|(id, _)| state.orders.get(id))
            .filter(|order| order.order.terminal);
        for order in active.chain(unsettled) {
            if order.order.total % lot != 0
                || order.order.filled % lot != 0
                || order.order.total / lot > self.maximum_order_lots
            {
                return Err("order outside released quantity support".into());
            }
        }
        Ok(())
    }
}

/// Fact kinds of a conditioning-only batch (review of #132 P0-A): public
/// book, ticker, mark, reference and funding-forecast updates carry no event
/// of the released model. Their likelihood is the no-arrival survival of the
/// model's events up to the batch and the conditioning of the observed
/// coordinates, which is what an unlabelled (`None`) batch means online.
/// Trades, fills, receipts, cash and gaps are not in this set: each needs a
/// released likelihood label, or is unknown (absent: the posterior freezes
/// and is re-filtered).
pub const CONDITIONING_KINDS: &[&str] = &[
    "mark",
    "reference",
    "ticker",
    "book_snapshot",
    "book_delta",
    "funding_forecast",
];
/// Whether a batch of these fact kinds is conditioning-only.
pub fn conditioning_only(kinds: &str) -> bool {
    kinds.split('+').all(|kind| {
        CONDITIONING_KINDS.contains(&kind)
            || matches!(
                kind,
                "health" | "request_counters" | "deadman" | "system_health" | ""
            )
    })
}
/// 已发布批次签名命名完整的接收批次（包含重复性），而非将每个事实视为独立似然。
pub fn batch_signature(facts: &[Fact]) -> String {
    let mut names: Vec<&str> = facts
        .iter()
        .filter_map(|f| {
            Some(match f {
                Fact::PublicObservation(_) => return None,
                Fact::FundingForecast(_) => "funding_forecast",
                Fact::AuthorityObservation(_) => return None,
                Fact::OfficialMark(_) => "mark",
                Fact::ReferencePrice(_) => "reference",
                Fact::PublicTrade(_) => "trade",
                Fact::HistoricalPublicTrade(_) => "historical_trade",
                Fact::Ticker(_) => "ticker",
                Fact::BookSnapshot(_) => "book_snapshot",
                Fact::BookDelta(_) => "book_delta",
                Fact::BookInvalid(_) => "book_invalid",
                Fact::Fill { .. } => "fill",
                Fact::Receipt(_) => "receipt",
                Fact::OrderTerminal { .. } => "order_terminal",
                Fact::Cash { .. } => "cash",
                Fact::Health(_) => "health",
                Fact::SystemHealth(_) => "system_health",
                Fact::RequestCounters { .. } => "request_counters",
                Fact::Deadman { .. } => "deadman",
            })
        })
        .collect();
    names.sort_unstable();
    names.join("+")
}

/// Prediction-before-outcome evaluation of one fitted model component on
/// real data (final design §6.4, §9.4: `ModelSupported(component, domain)`).
/// The release evidence identity binds all component sources. Each component
/// supplies its own prediction boundary and held-out coverage. `baseline` names the
/// declared simpler law it is compared with (Poisson rates for Hawkes, the
/// prior hazard for a delay, the template for the observed program) when
/// the fit has one. Written by the calibration from its own fits, never by
/// hand. It qualifies only this component on this data; it is not an action
/// qualification and grants no new risk by itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentQualification {
    pub component: String,
    /// Fingerprint of the scored Hawkes parameters for market:hawkes.
    pub hawkes_parameters_sha256: Option<String>,
    /// The real evidence cut, calibration plan and fit report used for the score.
    pub dataset_sha256: String,
    pub plan_sha256: String,
    pub report_sha256: String,
    /// Digest of the immutable evidence sources bound to the dataset.
    pub source_sha256: String,
    /// Model time span (s) of the held-out data.
    pub holdout_seconds: f64,
    /// Held-out event-time rescaling mean and standard error, required for
    /// the continuous-time `market:hawkes` release.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holdout_rescaled_mean: Option<(f64, f64)>,
    /// Model time (s) of the train / held-out split.
    pub split_time: f64,
    pub holdout_samples: u64,
    pub holdout_log_likelihood: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_log_likelihood: Option<f64>,
}
/// Components whose fit has a declared simpler law to beat: their
/// qualification must carry the baseline score (a missing one is Unknown,
/// not a pass).
pub fn declares_baseline(component: &str) -> bool {
    component == "market:hawkes"
        || component == "market:observed_program"
        || component.starts_with("delivery:latency:")
}
impl ComponentQualification {
    /// A real data identity equal to the release's prior evidence, real
    /// held-out samples, finite scores, and a held-out score no worse than
    /// the declared baseline.
    pub fn admit(&self, prior_evidence_hash: &str) -> Result<()> {
        let hex64 = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit());
        let what = &self.component;
        if what.trim().is_empty() {
            return Err("component qualification without a component name".into());
        }
        if !hex64(&self.dataset_sha256) || self.dataset_sha256.bytes().all(|b| b == b'0') {
            return Err(format!(
                "component qualification {what}: dataset sha256 is not a real data identity"
            ));
        }
        if !hex64(&self.plan_sha256) || !hex64(&self.report_sha256) {
            return Err(format!(
                "component qualification {what}: no calibration plan/report identity"
            ));
        }
        if !hex64(&self.source_sha256)
            || !(self.holdout_seconds.is_finite() && self.holdout_seconds > 0.0)
        {
            return Err(format!(
                "component qualification {what}: no raw evidence identity or held-out span"
            ));
        }
        if what == "market:hawkes" {
            if !self.hawkes_parameters_sha256.as_deref().is_some_and(hex64) {
                return Err("component qualification market:hawkes: missing parameter identity".into());
            }
            match self.holdout_rescaled_mean {
                Some((mean, se)) => {
                    if !crate::joint::statistics::rescaled_mean_calibrated(mean, se) {
                        return Err(format!(
                            "component qualification {what}: invalid held-out rescaled mean {mean} or standard error {se}"
                        ));
                    }
                }
                _ => {
                    return Err(format!(
                        "component qualification {what}: valid held-out time rescaling is required"
                    ));
                }
            }
        }
        if declares_baseline(what) && self.baseline_log_likelihood.is_none() {
            return Err(format!(
                "component qualification {what}: its declared baseline has no held-out score (Unknown)"
            ));
        }
        if self.dataset_sha256 != prior_evidence_hash {
            return Err(format!(
                "component qualification {what}: dataset differs from the release prior evidence"
            ));
        }
        if !self.split_time.is_finite()
            || self.holdout_samples == 0
            || !self.holdout_log_likelihood.is_finite()
            || self.baseline.is_some() != self.baseline_log_likelihood.is_some()
            || self.baseline_log_likelihood.is_some_and(|b| !b.is_finite())
        {
            return Err(format!(
                "component qualification {what}: no real held-out samples or a non-finite score"
            ));
        }
        if let Some(baseline) = self.baseline_log_likelihood
            && self.holdout_log_likelihood < baseline
        {
            return Err(format!(
                "component qualification {what}: predicts the held-out data worse than its baseline {} ({} < {baseline})",
                self.baseline.as_deref().unwrap_or("?"),
                self.holdout_log_likelihood
            ));
        }
        Ok(())
    }
}

/// 已发布模型制品：绑定交易所、产品、市场、校准窗口、特征/schema、规则与模型版本；
/// Proposal 通过同一安全和持久门。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRelease {
    /// [`RELEASE_SCHEMA_VERSION`].
    pub schema_version: u32,
    /// Source program used to assemble the released artifact.
    pub program: crate::joint::compile::Program,
    pub artifact: Artifact,
    pub artifact_hash: String,
    /// Implementation and released-law identity of the joint observation,
    /// physical propagation and first-arrival operators.
    pub joint_kernel_version: String,
    pub prior_evidence_hash: String,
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
    /// Required content quantization for current released observation law.
    /// Missing schema is not a release and cannot silently use fact-type tags.
    pub observation_schema: crate::observation::Schema,
    /// Held-out real-data qualification of each fitted component
    /// ([`ComponentQualification`]); [`ModelRelease::admit`] requires at
    /// least one and every one to pass.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qualifications: Vec<ComponentQualification>,
}
/// Protection while the model cannot decide. Recovery requires compatible
/// posterior/history evidence; elapsed waiting and outage counts grant nothing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelRecovery {
    /// Lifetime of cancel intents prepared while the model cannot decide.
    pub cancel_ttl_ns: u64,
}
/// Current [`ModelRelease`] format for the joint release and its source program.
pub const RELEASE_SCHEMA_VERSION: u32 = 46;
impl ModelRelease {
    /// Verify that the released artifact agrees with the source program.
    fn validate_provenance(&self) -> Result<()> {
        use crate::joint::controller::fingerprint;
        let program = &self.program;
        let model = program.model()?;
        let artifact = &self.artifact;
        if program.time_origin_ns != artifact.time_origin_ns
            || fingerprint(&model)? != fingerprint(&artifact.model)?
            || fingerprint(&program.binding)? != fingerprint(&artifact.binding)?
            || fingerprint(&program.execution)? != fingerprint(&artifact.execution)?
            || fingerprint(&program.action_support)? != fingerprint(&artifact.action_support)?
            || fingerprint(&program.action_evidence_summaries)?
                != fingerprint(&artifact.action_evidence_summaries)?
            || program.baseline_action != artifact.baseline_action
            || program.expires_ns != artifact.expires_ns
            || program.maximum_review_seconds != artifact.maximum_review_seconds
            || artifact.contract_hash.as_ref()
                != program
                    .contract
                    .as_ref()
                    .map(fingerprint)
                    .transpose()?
                    .as_ref()
        {
            return Err("release artifact is not the compilation of its program".into());
        }
        if fingerprint(&program.joint)? != fingerprint(&artifact.joint)? {
            return Err("joint kernel, numerical contract or causal seed differ from program".into());
        }
        Ok(())
    }

    fn validate_support(&self) -> Result<()> {
        self.support
            .validate_release(&self.artifact, self.program.contract.as_ref())?;
        if let Some(accounting) = &self.program.edge_accounting {
            let tick = self.program
                .contract
                .as_ref()
                .ok_or("edge accounting requires the contract")?
                .units()
                .tick as f64;
            if (self.support.minimum_official_mark as f64 / tick) < accounting.minimum_mark_ticks
                || (self.support.maximum_official_mark as f64 / tick)
                    > accounting.maximum_mark_ticks
            {
                return Err("edge accounting mark range does not cover the release support".into());
            }
        }
        Ok(())
    }
    /// The one admission of a release (final design §9.4), the same when it
    /// is built, verified, installed by a service or resumed: it is
    /// well-formed ([`Self::validate`]); its calibration has an identity;
    /// every fitted component passed its held-out real-data comparison; and
    /// the release contains the inputs needed for valuation and hard risk.
    /// The candidate's actual operator error and execution qualification are
    /// checked at the current posterior by Readiness.
    pub fn admit(&self) -> Result<()> {
        self.validate()?;
        self.admission_of_validated()
    }
    /// The part of [`Self::admit`] beyond [`Self::validate`], for a release
    /// that has just been validated.
    fn admission_of_validated(&self) -> Result<()> {
        let model = &self.artifact.model;
        if self.program.calibration_version.trim().is_empty()
            || model.calibration_version.trim().is_empty()
        {
            return Err("release admission: empty calibration_version".into());
        }
        if self.qualifications.is_empty() {
            return Err("release admission: no held-out real-data component qualification".into());
        }
        // One calibration made every qualification, and the released
        // calibration identity names it (`fit-v3:dataset=..:plan=..:report=..`).
        let first = &self.qualifications[0];
        let named = |field: &str, sha: &str| {
            self.program
                .calibration_version
                .contains(&format!("{field}={}", &sha[..sha.len().min(16)]))
        };
        if self.qualifications.iter().any(|q| {
            q.dataset_sha256 != first.dataset_sha256
                || q.plan_sha256 != first.plan_sha256
                || q.report_sha256 != first.report_sha256
        }) || first.plan_sha256.len() != 64
            || first.report_sha256.len() != 64
            || !named("dataset", &first.dataset_sha256)
            || !named("plan", &first.plan_sha256)
            || !named("report", &first.report_sha256)
        {
            return Err(
                "release admission: component qualifications do not come from the release's one calibration".into(),
            );
        }
        if self
            .qualifications
            .iter()
            .any(|q| q.source_sha256 != first.source_sha256)
        {
            return Err(
                "release admission: component qualifications name different raw evidence".into(),
            );
        }
        let fifo = self.artifact.joint.law.fifo.as_ref()
            .ok_or("release admission: missing public FIFO law")?;
        let qualification = self.qualifications.iter()
            .find(|q| q.component == "market:hawkes")
            .ok_or("release admission: FIFO Hawkes has no qualification")?;
        let identity = crate::joint::controller::fingerprint(&**fifo.hawkes_parameters()?)?;
        if qualification.hawkes_parameters_sha256.as_deref() != Some(identity.as_str()) {
            return Err("release admission: FIFO Hawkes parameters differ from the qualified public law".into());
        }
        let mut components = std::collections::BTreeSet::new();
        for qualification in &self.qualifications {
            if !components.insert(qualification.component.as_str()) {
                return Err(format!(
                    "release admission: duplicate component qualification {}",
                    qualification.component
                ));
            }
            qualification.admit(&self.prior_evidence_hash)?;
        }
        let unknown = self.artifact.release_value_errors();
        if !unknown.is_empty() {
            return Err(format!(
                "release admission: missing release valuation inputs {unknown:?}"
            ));
        }
        self.program.check_risk_release(&self.artifact)?;
        Ok(())
    }
    pub fn validate(&self) -> Result<()> {
        if self.artifact.lineage.is_some() {
            return Err("a model release must contain the original compiled artifact".into());
        }
        self.artifact.validate()?;
        if self.joint_kernel_version != self.artifact.current_joint_kernel_version()? {
            return Err("release joint kernel version differs from the current operators; rebuild the release".into());
        }
        self.validate_envelope()?;
        self.validate_provenance()
    }

    fn validate_envelope(&self) -> Result<()> {
        self.validate_support()?;
        if self.schema_version != RELEASE_SCHEMA_VERSION
            || self.artifact_hash != self.artifact.identity()?.0
            || self.artifact.contract_hash.is_none()
            || self.maximum_market_age_ns == 0
            || self.prior_evidence_hash.len() != 64
            || !self
                .prior_evidence_hash
                .bytes()
                .all(|b| b.is_ascii_hexdigit())
            || self.batch_labels.is_empty()
            || self.initial_flow.is_empty()
            || self.recovery.as_ref().is_some_and(|r| r.cancel_ttl_ns == 0)
        {
            return Err("incomplete or incompatible fixed model release".into());
        }
        self.artifact.initial_risk_resources()?;
        self.observation_schema.validate()?;
        // A public gap or a delayed historical trade needs no released law:
        // without one the session freezes the posterior and re-filters (gap
        // = unknown), which is the safe reading; an artificial rate would be
        // an unidentified missingness law (review of #132).
        for (mode_index, mode) in self.artifact.model.modes.iter().enumerate() {
            let flow = mode
                .flows
                .iter()
                .find(|f| f.id == self.initial_flow)
                .ok_or("release initial flow missing in a mode")?;
            let law = &self.artifact.joint.law;
            // A frontier state receives nothing: the posterior is outside
            // the materialized support before any receipt could arrive there.
            if law.is_frontier(mode_index) {
                continue;
            }
            for (signature, label) in &self.batch_labels {
                if !joint_support::supports_receipt(
                    law,
                    mode_index,
                    flow,
                    signature,
                    label.as_deref(),
                )
                {
                    return Err(format!(
                        "release batch {signature} label {label:?} lacks its receipt channel in mode {mode_index} flow {}",
                        flow.id
                    ));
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
    pub prior_evidence_hash: String,
    pub support: SupportDomain,
    pub batch_labels: BTreeMap<String, Option<String>>,
    pub initial_flow: String,
    pub maximum_market_age_ns: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery: Option<ModelRecovery>,
    /// Required observation quantization; no implicit default.
    pub observation_schema: crate::observation::Schema,
    /// Component qualifications written by the calibration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qualifications: Vec<ComponentQualification>,
}
/// A release that passed [`ModelRelease::validate`] in this process, with
/// whether it also passed [`ModelRelease::admit`], and that cannot have
/// changed since: the value is private and only read. The single writer
/// installs one without repeating the whole-release validation that the
/// thread which built or loaded it already ran.
#[derive(Debug, Clone)]
pub struct CheckedRelease {
    release: ModelRelease,
    admitted: bool,
}
impl CheckedRelease {
    /// Structurally valid: enough for a no-send Shadow.
    pub fn validated(release: ModelRelease) -> Result<Self> {
        release.validate()?;
        let admitted = release.admission_of_validated().is_ok();
        Ok(Self { release, admitted })
    }
    /// Production admission, required outside a no-send Shadow.
    pub fn admitted(release: ModelRelease) -> Result<Self> {
        release.admit()?;
        Ok(Self {
            release,
            admitted: true,
        })
    }
    pub fn is_admitted(&self) -> bool {
        self.admitted
    }
    pub fn into_release(self) -> ModelRelease {
        self.release
    }
}
impl std::ops::Deref for CheckedRelease {
    type Target = ModelRelease;
    fn deref(&self) -> &ModelRelease {
        &self.release
    }
}
impl ReleaseBuild {
    /// Builds and checks once: a diagnostic build is validated and reports
    /// whether it would also be admitted; a production build is admitted.
    pub fn build_checked(self, diagnostic_only: bool) -> Result<CheckedRelease> {
        if self.program.contract.is_none() {
            return Err("release requires explicit contract and units".into());
        }
        // Compilation validates the artifact derived directly from this
        // program. Files received across a process boundary use validate().
        let artifact = self.program.compile_release()?;
        let release = ModelRelease {
            schema_version: RELEASE_SCHEMA_VERSION,
            program: self.program,
            artifact_hash: artifact.identity()?.0,
            joint_kernel_version: artifact.current_joint_kernel_version()?,
            artifact,
            prior_evidence_hash: self.prior_evidence_hash,
            support: self.support,
            batch_labels: self.batch_labels,
            initial_flow: self.initial_flow,
            maximum_market_age_ns: self.maximum_market_age_ns,
            recovery: self.recovery,
            observation_schema: self.observation_schema,
            qualifications: self.qualifications,
        };
        release.validate_envelope()?;
        let admitted = if diagnostic_only {
            release.admission_of_validated().is_ok()
        } else {
            release.admission_of_validated()?;
            true
        };
        Ok(CheckedRelease { release, admitted })
    }
}

/// Canonical market evidence that is momentarily absent or older than the
/// release's freshness bound (after a reconnect, or while a stream lags).
pub const MARKET_STATE_UNAVAILABLE: &str = "canonical market state unavailable";
pub const MARKET_EVIDENCE_STALE: &str = "canonical market evidence outside release freshness";

/// The market observations a joint frame or prior needs are missing, not
/// contradicted: an observation gap the posterior is frozen across and
/// re-formed after (final design §12), never a model fault.
pub fn market_evidence_unavailable(error: &str) -> bool {
    error == MARKET_STATE_UNAVAILABLE || error == MARKET_EVIDENCE_STALE
}

fn checked_reference<'a>(
    state: &'a State,
    now_ns: u64,
    support: &SupportDomain,
    maximum_market_age_ns: u64,
) -> Result<&'a crate::facts::OfficialMark> {
    let book_invalid = state.book.invalid.is_some()
        || state.system_health.as_ref().is_some_and(|health| !health.book.is_usable(state.clock_ns));
    if book_invalid || state.book.coverage.is_none() || now_ns < state.clock_ns {
        return Err(MARKET_STATE_UNAVAILABLE.into());
    }
    support.check(state)?;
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
            return Err(MARKET_EVIDENCE_STALE.into());
        }
    }
    Ok(reference)
}

/// Check market freshness and released support without copying the book.
pub fn deliverable(
    state: &State,
    now_ns: u64,
    support: &SupportDomain,
    maximum_market_age_ns: u64,
) -> Result<()> {
    checked_reference(state, now_ns, support, maximum_market_age_ns).map(|_| ())
}

pub fn delivered(
    state: &State,
    time_origin_ns: u64,
    now_ns: u64,
    support: &SupportDomain,
    maximum_market_age_ns: u64,
) -> Result<Delivered> {
    delivered_from(state, time_origin_ns, now_ns, support, maximum_market_age_ns, true)
}

/// Scalars for consumers that read canonical depth and order facts from Core.
/// The canonical units of every level are checked as in `delivered`.
pub fn delivered_projection(
    state: &State,
    time_origin_ns: u64,
    now_ns: u64,
    support: &SupportDomain,
    maximum_market_age_ns: u64,
) -> Result<Delivered> {
    delivered_from(state, time_origin_ns, now_ns, support, maximum_market_age_ns, false)
}

fn delivered_from(
    state: &State,
    time_origin_ns: u64,
    now_ns: u64,
    support: &SupportDomain,
    maximum_market_age_ns: u64,
    full_snapshot: bool,
) -> Result<Delivered> {
    let units = state.config.contract.units();
    let reference = checked_reference(state, now_ns, support, maximum_market_age_ns)?;
    let tick = units.tick;
    let lot = units.lot;
    let levels = |book: &crate::facts::Levels| -> Result<BTreeMap<i64, i64>> {
        if !full_snapshot {
            for (p, q) in book.iter() {
                if p % tick != 0 || q % lot != 0 {
                    return Err("nonintegral canonical model units".into());
                }
            }
            return Ok(BTreeMap::new());
        }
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
        received_ns: now_ns,
        time: crate::joint::belief_qvi::model_time(time_origin_ns, now_ns)?,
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
        market_source_time: crate::joint::belief_qvi::model_time(
            time_origin_ns,
            state.book.receive_ns,
        )?,
    };
    if !full_snapshot {
        return Ok(d);
    }
    for (id, o) in &state.orders {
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
