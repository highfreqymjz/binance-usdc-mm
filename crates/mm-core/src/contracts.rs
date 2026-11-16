//! Versioned product/account inputs. Neither exchange names nor wire enums
//! select a strategy. Rules must be supplied by the outer venue adapter.
use crate::rules::LimitRules;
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
    /// The venue's price band around the official mark (Binance
    /// `PERCENT_PRICE`), checked by the kernel before a post or amend is
    /// sent (`engine::PriceBandGate`). `None` where the venue has none
    /// a venue); then it is not serialized, so contracts without it keep
    /// their fingerprints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub price_band: Option<crate::rules::PriceBand>,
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
        crate::risk::maintenance(0, &self.maintenance)?;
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

/// `spread_ticks * tick * (D - f) > 2 * f * bid_price`, both sides exact.
fn passive_round_trip_sides(
    maker_fee_millibp: i64,
    tick: i64,
    bid_price: i64,
) -> Result<(i128, i128)> {
    if tick <= 0
        || bid_price <= 0
        || !(-MAXIMUM_FEE_MILLIBP + 1..MAXIMUM_FEE_MILLIBP).contains(&maker_fee_millibp)
    {
        return Err("invalid passive spread gate operands".into());
    }
    let fee = i128::from(maker_fee_millibp);
    let per_tick = i128::from(tick) * (FEE_RATE_DENOMINATOR - fee);
    let fees = 2 * fee * i128::from(bid_price);
    Ok((per_tick, fees))
}
/// Smallest touch spread, in ticks, at which a passive buy at `bid_price` and
/// a passive sell one spread higher is strictly profitable after the maker fee
/// on both legs. Linear contracts only: fee = rate * price * quantity, with
/// `tick` and `bid_price` in the same integer price units. Per-fill fee
/// rounding, funding and adverse selection are not covered.
pub fn minimum_profitable_passive_spread_ticks(
    maker_fee_millibp: i64,
    tick: i64,
    bid_price: i64,
) -> Result<i64> {
    let (per_tick, fees) = passive_round_trip_sides(maker_fee_millibp, tick, bid_price)?;
    // A spread is at least one tick; zero or negative fees are covered by it.
    let ticks = if fees <= 0 { 1 } else { fees / per_tick + 1 };
    i64::try_from(ticks).map_err(|_| "passive spread gate overflow".into())
}
/// Whether half of a `spread_ticks` touch spread strictly exceeds the average
/// maker fee per leg, i.e. the round trip above earns more than it pays.
pub fn half_spread_covers_maker_fee(
    maker_fee_millibp: i64,
    tick: i64,
    bid_price: i64,
    spread_ticks: i64,
) -> Result<bool> {
    if spread_ticks <= 0 {
        return Err("spread must be at least one tick".into());
    }
    let (per_tick, fees) = passive_round_trip_sides(maker_fee_millibp, tick, bid_price)?;
    let earned = i128::from(spread_ticks)
        .checked_mul(per_tick)
        .ok_or("passive spread gate overflow")?;
    Ok(earned > fees)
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
/// Unbounded placeholder for observation-only sessions (no model). A model
/// release refuses it: see [`SupportDomain::validate_release`].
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
            let offset = artifact.model.hidden_states - 1;
            let tick = units.tick as f64;
            for (i, feature) in artifact.binding.features.iter().enumerate() {
                let range = match feature {
                    crate::joint::qvi_runtime::Feature::Reference => Some((
                        self.minimum_reference as f64 / tick,
                        self.maximum_reference as f64 / tick,
                    )),
                    crate::joint::qvi_runtime::Feature::MarkPrice => Some((
                        self.minimum_official_mark as f64 / tick,
                        self.maximum_official_mark as f64 / tick,
                    )),
                    crate::joint::qvi_runtime::Feature::Inventory => Some((
                        -(self.maximum_inventory_lots as f64),
                        self.maximum_inventory_lots as f64,
                    )),
                    _ => None,
                };
                if let Some((low, high)) = range {
                    let axis = artifact
                        .value
                        .domain
                        .axes
                        .get(offset + i)
                        .ok_or("feature axis outside value domain")?;
                    if low < axis[0] || high > axis[axis.len() - 1] {
                        return Err(format!(
                            "release support for {feature:?} exceeds the value domain [{}, {}]",
                            axis[0],
                            axis[axis.len() - 1]
                        ));
                    }
                }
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
        let inventory_lots = state.ledger.position / lot;
        if state.ledger.position % lot != 0
            || inventory_lots
                .checked_abs()
                .is_none_or(|lots| lots > self.maximum_inventory_lots)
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
/// The component was fitted on the records of `dataset_sha256` up to
/// `split_time` and scored on the records after it. `baseline` names the
/// declared simpler law it is compared with (Poisson rates for Hawkes, the
/// prior hazard for a delay, the template for the observed program) when
/// the fit has one. Written by the calibration from its own fits, never by
/// hand. It qualifies only this component on this data; it is not an action
/// qualification and grants no new risk by itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ComponentQualification {
    pub component: String,
    /// The evidence chain the score came from: the exported real dataset,
    /// the calibration plan and the fit report (`calibrate-release`).
    /// `verify-release --dataset --plan` recomputes the calibration and
    /// requires the same report and qualifications.
    pub dataset_sha256: String,
    pub plan_sha256: String,
    pub report_sha256: String,
    /// sha256 of the dataset's list of raw evidence inputs (path, bytes and
    /// sha256 of each evidence WAL or recording it was exported from): the
    /// immutable source the dataset says it came from. `export-training`
    /// is deterministic, so re-exporting those inputs gives the dataset back.
    pub source_sha256: String,
    /// Model time span (s) of the held-out data.
    pub holdout_seconds: f64,
    /// For a point process: the held-out time-rescaling check (compensator
    /// increments are Exp(1) under the fitted law): their mean and its
    /// standard error. Required for `market:hawkes`; the mean must be within
    /// two standard errors of 1, or the fitted law is rejected on its own
    /// held-out data whatever its likelihood against the baseline.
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
            match self.holdout_rescaled_mean {
                Some((mean, se)) if mean.is_finite() && se.is_finite() && se > 0.0 => {
                    if (mean - 1.0).abs() > 2.0 * se {
                        return Err(format!(
                            "component qualification {what}: held-out time-rescaled mean {mean} is not within two standard errors ({se}) of 1; the fitted law is rejected"
                        ));
                    }
                }
                _ => {
                    return Err(format!(
                        "component qualification {what}: no held-out time-rescaling check (Unknown)"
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
    /// The program the artifact was compiled from and the error inputs it
    /// was released with. [`ModelRelease::validate`] checks that the
    /// artifact's model, binding, execution, domain and the source of every
    /// error term follow from them (no solve); [`ModelRelease::verify_rebuild`]
    /// rebuilds the whole release from them and requires the same artifact
    /// hash, so a value function or error term written by hand is refused.
    pub program: crate::joint::compile::Program,
    pub errors: crate::joint::compile::ErrorEstimation,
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
    /// Required content quantization for current released observation law.
    /// Missing schema is not a release and cannot silently use fact-type tags.
    pub observation_schema: crate::observation::Schema,
    /// Declared bound (ns) on the delivery of an own fill's private
    /// notification after the public trade that caused it (review of #132
    /// P0-B). Online, a public trade that could have hit an own order is held
    /// until the private watermark passes it by this bound and is then
    /// labelled with the own-fill outcome actually notified (one joint
    /// event); a fill notified later, or with no held trade, is a model
    /// fault. Absent: no joint deferral (own fills are then unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_fill_delivery_ns: Option<u64>,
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
/// Version of the [`ModelRelease`] format.
///
/// - 1: the artifact with its error budget, as built.
/// - 2: the release carries the `program` and the error inputs (`errors`)
///   it was built from; the source of every error term must follow from
///   them (audit A: a computed term rewritten as declared is refused), and a
///   release can be rebuilt and compared. Error inputs may be unknown.
/// - 3: no elapsed/statistical rewarm admission; recovery policy carries
///   protection only. Old reset/wait releases require explicit rebuilding.
/// - 4: held-out real-data component qualifications; admission
///   ([`ModelRelease::admit`]) no longer depends on the model's structure
///   (hidden-state count, Hawkes or queue terms).
pub const RELEASE_SCHEMA_VERSION: u32 = 4;
impl ModelRelease {
    /// The build request this release says it came from.
    pub fn build_request(&self) -> ReleaseBuild {
        ReleaseBuild {
            program: self.program.clone(),
            initial: self.initial.clone(),
            prior_evidence_hash: self.prior_evidence_hash.clone(),
            risk_resources: self.risk_resources.clone(),
            support: self.support.clone(),
            batch_labels: self.batch_labels.clone(),
            initial_flow: self.initial_flow.clone(),
            maximum_market_age_ns: self.maximum_market_age_ns,
            recovery: self.recovery.clone(),
            errors: self.errors.clone(),
            observation_schema: self.observation_schema.clone(),
            private_fill_delivery_ns: self.private_fill_delivery_ns,
            qualifications: self.qualifications.clone(),
        }
    }
    /// Rebuilds the release from its own program and error inputs (every
    /// solve of the build, error re-solves included) and requires the same
    /// artifact hash. Offline (`verify-release`): as costly as the build.
    #[cfg(feature = "offline-model-tools")]
    pub fn verify_rebuild(&self) -> Result<()> {
        self.validate()?;
        let rebuilt = self.build_request().build()?;
        if rebuilt.artifact_hash != self.artifact_hash {
            return Err(
                "release does not rebuild from its own program and error inputs (value function \
                 or error terms differ)"
                    .into(),
            );
        }
        Ok(())
    }
    /// The structural part of the provenance check (no solve): the artifact
    /// is the program's, and each error term has the source its input
    /// names. Numerical terms can only be the re-solve sources, on this
    /// domain and this time step.
    fn validate_provenance(&self) -> Result<()> {
        use crate::joint::compile::Estimate;
        use crate::joint::controller::fingerprint;
        use crate::joint::qvi::ErrorSource;
        let program = &self.program;
        let model = program.model()?;
        let artifact = &self.artifact;
        if fingerprint(&model)? != fingerprint(&artifact.model)?
            || fingerprint(&program.binding)? != fingerprint(&artifact.binding)?
            || fingerprint(&program.execution)? != fingerprint(&artifact.execution)?
            || fingerprint(&program.action_qualifications)?
                != fingerprint(&artifact.action_qualifications)?
            || fingerprint(&program.domain)? != fingerprint(&artifact.value.domain)?
            || program.baseline_action != artifact.baseline_action
            || program.expires_ns != artifact.expires_ns
            || program.maximum_review_seconds != artifact.maximum_review_seconds
            || program.clock != artifact.clock
            || program
                .adverse_selection
                .as_ref()
                .map(|a| &a.estimate_sha256)
                != artifact.adverse_selection_sha256.as_ref()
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
        let error = &artifact.value.error;
        let domain = &program.domain;
        let mut refined = domain.clone();
        for axis in &mut refined.axes {
            *axis = crate::joint::qvi::refine_axis(axis)?;
        }
        refined.maximum_nodes = self.errors.maximum_nodes;
        let numerical_ok = matches!(
            error.interpolation.as_ref().map(|t| &t.source),
            Some(ErrorSource::GridRefinement { nodes, refined_nodes, .. })
                if *nodes == domain.size()? && *refined_nodes == refined.size()?
        ) && matches!(
            error.time_discretization.as_ref().map(|t| &t.source),
            Some(ErrorSource::TimeStepHalving { time_step, cfl, .. })
                if *time_step == program.numerical.time_step / 2.0
                    && *cfl == program.numerical.cfl / 2.0
        ) && matches!(
            error.state_truncation.as_ref().map(|t| &t.source),
            Some(ErrorSource::TruncationExtension { extended_axes, .. })
                if *extended_axes == crate::joint::compile::truncated_axes(&model, domain)
        );
        if !numerical_ok {
            return Err(
                "release numerical error terms are not the re-solve estimates of its own domain \
                 and time step"
                    .into(),
            );
        }
        let named = [
            (
                "action_restriction",
                &self.errors.action_restriction,
                &error.action_restriction,
            ),
            (
                "belief_compression",
                &self.errors.belief_compression,
                &error.belief_compression,
            ),
            ("statistical", &self.errors.statistical, &error.statistical),
            ("structural", &self.errors.structural, &error.structural),
            ("event_tail", &self.errors.event_tail, &error.event_tail),
        ];
        for (name, input, term) in named {
            let ok = match (input, term) {
                (Estimate::Unknown { .. }, None) => true,
                (Estimate::Declared(bound), Some(term)) => {
                    term.money == bound.money
                        && term.source
                            == ErrorSource::Declared {
                                evidence_sha256: bound.evidence_sha256.clone(),
                                description: bound.description.clone(),
                            }
                }
                (Estimate::Computed { .. } | Estimate::Perturbation { .. }, Some(term)) => {
                    matches!(&term.source, ErrorSource::Declared { description, .. }
                        if description.starts_with("computed by compile_release"))
                }
                _ => false,
            };
            if !ok {
                return Err(format!(
                    "release {name} error term does not follow from its input"
                ));
            }
        }
        if let Some(accounting) = &program.edge_accounting {
            let tick = program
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
    /// every fitted component passed its held-out real-data comparison;
    /// every value error term is known; and, when an action can add risk,
    /// it carries the joint belief, structured execution modes, fixed
    /// terminal T and per-action real own-order qualification
    /// (`Program::check_risk_release`) plus the no-new-risk and gated
    /// values the decision gate compares against. The model's structure
    /// (number of hidden states, Hawkes or queue terms) is not a criterion.
    /// Passing admits the release, not any action: per-candidate Readiness
    /// still decides each proposal.
    pub fn admit(&self) -> Result<()> {
        self.validate()?;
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
        // The components the released model depends on must each be
        // qualified: a Hawkes memory with received marks needs the Hawkes
        // fit's qualification; one passing component does not qualify the
        // rest of the kernel.
        let uses_hawkes = self
            .program
            .memory
            .iter()
            .any(|memory| !memory.received_marks.is_empty());
        if uses_hawkes
            && !self
                .qualifications
                .iter()
                .any(|q| q.component == "market:hawkes")
        {
            return Err(
                "release admission: the model uses a Hawkes memory but has no market:hawkes qualification".into(),
            );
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
        let unknown = self.artifact.unknown_value_errors();
        if !unknown.is_empty() {
            return Err(format!(
                "release admission: unknown value error terms {unknown:?}; the decision gate has no error bound"
            ));
        }
        self.program.check_risk_release(&self.artifact)?;
        if self.artifact.can_add_risk()? {
            if self.artifact.restricted_value.is_none() {
                return Err(
                    "release admission: risk-capable release has no no-new-risk value".into(),
                );
            }
            match &self.artifact.gated_value {
                Some(gated)
                    if gated.admission_bound.is_finite() && gated.admission_bound >= 0.0 => {}
                _ => {
                    return Err(
                        "release admission: risk-capable release has no gated value with a finite admission bound"
                            .into(),
                    );
                }
            }
        }
        Ok(())
    }
    pub fn validate(&self) -> Result<()> {
        self.artifact.validate()?;
        self.support.validate_release(&self.artifact, None)?;
        if self.schema_version != RELEASE_SCHEMA_VERSION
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
            || self.recovery.as_ref().is_some_and(|r| r.cancel_ttl_ns == 0)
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
        self.observation_schema.validate()?;
        // A public gap or a delayed historical trade needs no released law:
        // without one the session freezes the posterior and re-filters (gap
        // = unknown), which is the safe reading; an artificial rate would be
        // an unidentified missingness law (review of #132).
        for (signature, label) in &self.batch_labels {
            if label.is_none() && !conditioning_only(crate::observation::kinds(signature)) {
                return Err(
                    "stochastic market/account batch requires its released likelihood label".into(),
                );
            }
        }
        self.validate_provenance()?;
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
    /// Error budget inputs; every term of the released budget must be known.
    pub errors: crate::joint::compile::ErrorEstimation,
    /// Required observation quantization; no legacy default.
    pub observation_schema: crate::observation::Schema,
    /// Declared bound (ns) on the delivery of an own fill's private
    /// notification after the public trade that caused it (review of #132
    /// P0-B). Online, a public trade that could have hit an own order is held
    /// until the private watermark passes it by this bound and is then
    /// labelled with the own-fill outcome actually notified (one joint
    /// event); a fill notified later, or with no held trade, is a model
    /// fault. Absent: no joint deferral (own fills are then unknown).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub private_fill_delivery_ns: Option<u64>,
    /// Component qualifications written by the calibration.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub qualifications: Vec<ComponentQualification>,
}
impl ReleaseBuild {
    #[cfg(feature = "offline-model-tools")]
    pub fn build(self) -> Result<ModelRelease> {
        if self.program.contract.is_none() {
            return Err("release requires explicit contract and units".into());
        }
        let artifact = self.program.compile_release(&self.errors)?.artifact;
        self.support
            .validate_release(&artifact, self.program.contract.as_ref())?;
        // Unknown terms are allowed: the release then admits no new risk
        // (the gate has no bound). The numerical ones are always computed.
        let unknown = artifact.unknown_value_errors();
        if unknown.iter().any(|t| {
            matches!(
                *t,
                "interpolation" | "time_discretization" | "state_truncation"
            )
        }) {
            return Err(format!(
                "release numerical error terms unknown: {unknown:?}"
            ));
        }
        let release = ModelRelease {
            schema_version: RELEASE_SCHEMA_VERSION,
            program: self.program,
            errors: self.errors,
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
            observation_schema: self.observation_schema,
            private_fill_delivery_ns: self.private_fill_delivery_ns,
            qualifications: self.qualifications,
        };
        release.admit()?;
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
            return Err("canonical market evidence outside release freshness".into());
        }
    }
    let tick = units.tick;
    let lot = units.lot;
    let levels = |book: &crate::facts::Levels| -> Result<BTreeMap<i64, i64>> {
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
