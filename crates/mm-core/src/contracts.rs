//! Versioned product/account inputs. Neither exchange names nor wire enums
//! select a strategy. Rules must be supplied by the outer venue adapter.
use crate::{Result, Units, joint::controller::Identity};
use serde::{Deserialize, Serialize};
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
        if let Some(expires) = self.expires_ms {
            if expires <= self.effective_ms {
                return Err("fee schedule expiry precedes effective time".into());
            }
        }
        if self.maker_fee_bp < 0 || self.taker_fee_bp < 0 {
            return Err("negative fee rate".into());
        }
        Ok(())
    }
    /// 判断在给定时间是否仍然生效且可用于新增风险。
    pub fn usable_at(&self, now_ms: u64) -> bool {
        self.eligible && now_ms >= self.effective_ms && self.expires_ms.is_none_or(|e| now_ms < e)
    }
}
