//! Versioned product/account inputs. Neither exchange names nor wire enums
//! select a strategy. Rules must be supplied by the outer venue adapter.
use crate::rules::LimitRules;
use crate::{Result, Units, joint::controller::Identity};
use serde::{Deserialize, Serialize};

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

    pub fn minimum_post_lots(&self, price: i64) -> Result<i64> {
        // The venue minimum is in price-atom x quantity-atom units, exactly
        // as `LimitRules::check` compares it, not in money atoms: with
        // money_decimals above price + quantity decimals (SOLUSDC at 8 vs
        // 2 + 2) `notional` is 10^4 larger and gave one lot, which `check`
        // then refused as below the minimum notional, so no probe formed.
        let per_atom = i128::from(price);
        if per_atom <= 0 {
            return Err("minimum post lots needs a positive price".into());
        }
        let minimum_notional = self.limits.min_notional_product_atoms;
        let by_notional = if minimum_notional > 0 {
            1 + (minimum_notional - 1) / per_atom
        } else {
            0
        };
        let atoms = by_notional.max(i128::from(self.limits.min_quantity));
        let lot = i128::from(self.units().lot);
        let lots = 1 + (atoms.max(1) - 1) / lot;
        i64::try_from(lots).map_err(|_| "minimum post lots overflow".into())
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
    pub(crate) fn margin_requirement(&self, notional: i128) -> Result<i128> {
        let (numerator, denominator) = self.initial_margin_rate();
        let initial = ratio_ceil(notional, numerator, denominator)?;
        let maintenance = crate::risk::maintenance(notional, &self.maintenance)?;
        Ok(initial.max(maintenance))
    }
    pub(crate) fn exit_reserve(&self, notional: i128) -> Result<i128> {
        ratio_ceil(notional, self.exit_reserve_numerator, self.exit_reserve_denominator)
    }
    pub fn required_margin(&self, notional: i128) -> Result<i128> {
        self.margin_requirement(notional)?
            .checked_add(self.exit_reserve(notional)?)
            .ok_or_else(|| "margin reserve overflow".into())
    }

    pub fn position_margin_at_mark(&self, position: i64, mark: i64) -> Result<i128> {
        let held = position.checked_abs().ok_or("economic position overflow")?;
        self.margin_requirement(self.notional(mark, held)?)
    }

    /// Economic margin for a known one-way position and a live order. The
    /// inventory margin is priced separately at the Mark. Only lots that
    /// open exposure on this order's side require additional order capital.
    /// Quantities are venue atoms; this does not grant order admission.
    pub fn opening_order_margin(&self, position: i64, side: i8, quantity: i64, price: i64) -> Result<i128> {
        if quantity < 0 || !matches!(side, -1 | 1) {
            return Err("invalid economic order exposure".into());
        }
        let aligned = i128::from(position) * i128::from(side);
        let before = i64::try_from(aligned.max(0)).map_err(|_| "economic position overflow")?;
        let after = i64::try_from((aligned + i128::from(quantity)).max(0)).map_err(|_| "economic order overflow")?;
        Ok((self.margin_requirement(self.notional(price, after)?)?
            - self.margin_requirement(self.notional(price, before)?)?).max(0))
    }

    /// Bound a rounded margin increment over reachable post-order
    /// positions. Within a bracket each rate has a bounded increment.
    /// Across brackets retain upward jumps and separate rounding.
    pub(crate) fn opening_order_margin_upper(
        &self, max_post_order_position: i64, quantity: i64, price: i64,
    ) -> Result<i128> {
        if quantity == 0 || max_post_order_position == 0 {
            return Ok(0);
        }
        let limit = self.notional(price, max_post_order_position)?;
        self.margin_requirement(limit)?;
        let delta = self.notional(price, quantity.min(max_post_order_position))?;
        let (numerator, denominator) = self.initial_margin_rate();
        let mut within_bracket = ratio_ceil(delta, numerator, denominator)?;
        let mut across_brackets = 0_i128;
        for bracket in self.maintenance.iter().take_while(|bracket| bracket.floor <= limit) {
            within_bracket = within_bracket.max(ratio_ceil(
                delta, bracket.rate_numerator, bracket.rate_denominator,
            )?);
            if bracket.floor > 0 {
                let jump = self.margin_requirement(bracket.floor)?
                    - self.margin_requirement(bracket.floor - 1)?;
                across_brackets = across_brackets.checked_add(jump.max(0))
                    .and_then(|bound| bound.checked_add(1))
                    .ok_or("economic margin bracket bound overflow")?;
            }
        }
        within_bracket.checked_add(across_brackets)
            .ok_or_else(|| "economic margin increment bound overflow".into())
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
            .checked_add(self.exit_reserve(notional)?)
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

