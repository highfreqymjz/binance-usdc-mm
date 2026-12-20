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
/// A configuration carrying a retired field (the owner's exit reserve
/// ratio, replaced by `State::exit_liability`) is refused, not ignored.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// Venue liquidation clearance rate in 10^-18 units. Never substitute
    /// the commission schedule for a missing liquidation rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub liquidation_fee_18: Option<i128>,
    /// The venue's price band around the official mark (Binance
    /// `PERCENT_PRICE`), checked by the kernel before a post or amend is
    /// sent (`State::price_band_gate`). `None` where the venue has none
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
        {
            return Err("invalid exact linear-contract/account rules".into());
        }
        self.account_policy.validate()?;
        if self.liquidation_fee_18.is_some_and(|fee| !(0..=10_i128.pow(18)).contains(&fee)) {
            return Err("invalid liquidation clearance rate".into());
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
        if !self.maintenance.is_empty() || self.capabilities.post_only || self.capabilities.cancel
            || self.capabilities.amend_loses_priority || self.capabilities.reduce_only_limit
            || self.capabilities.reduce_only_market
        {
            crate::risk::validate_maintenance(&self.maintenance)?;
        }
        Ok(())
    }
    /// Startup gate for any deployment that may hold orders or inventory:
    /// it must be able to cancel and to send at least one reduce-only form.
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
    /// Rule updates may change order admission while leaving booked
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

    // For a fixed rules version the original signed price and total uniquely
    // identify a sub-notional GTX. Never classify by remaining quantity.
    pub fn maker_reduce_only(&self, price: i64, quantity: i64) -> Result<bool> {
        let reduce = self.limits.below_notional(price, quantity);
        self.limits.check(price, quantity, reduce)?;
        if reduce && !(self.capabilities.post_only && self.capabilities.reduce_only_limit) {
            return Err("passive reduce-only not supported".into());
        }
        Ok(reduce)
    }

    pub(crate) fn minimum_maker_lots(&self, price: i64, closing: i64) -> Result<i64> {
        let ordinary = self.minimum_post_lots(price)?;
        if closing > 0 && closing < ordinary && self.capabilities.reduce_only_limit
            && self.capabilities.post_only
        {
            return Ok(1 + (self.limits.min_quantity - 1) / self.units().lot);
        }
        Ok(ordinary)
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
    pub(crate) fn margin_requirement(&self, notional: i128) -> Result<i128> {
        let (numerator, denominator) = self.initial_margin_rate();
        let initial = ratio_ceil(notional, numerator, denominator)?;
        let maintenance = crate::risk::maintenance(notional, &self.maintenance)?;
        Ok(initial.max(maintenance))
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

#[test]
fn passive_close_exempts_notional_only() {
    let mut c = Contract {
        identity: Identity { venue:"v".into(), account:"a".into(), instrument:"x".into(),
            settlement_currency:"c".into(), rules_version:1, model_version:1, mandate_version:1 },
        limits: LimitRules { symbol:"x".into(), version:1,
            units:Units { price_decimals:2, quantity_decimals:2, tick:1, lot:2 },
            min_price:1, max_price:0, min_quantity:4, max_quantity:100,
            min_notional_product_atoms:1000 },
        market_limits:None, multiplier_numerator:1, multiplier_denominator:1, money_decimals:4,
        capabilities: Capabilities { post_only:true, cancel:true, amend_loses_priority:true,
            reduce_only_limit:true, reduce_only_market:false },
        account_policy:AccountPolicy { leverage:1, margin_mode:MarginMode::Isolated,
            position_mode:PositionMode::OneWay, auto_add_margin:false },
        maintenance:vec![], liquidation_fee_18:None, price_band:None,
    };
    assert_eq!(c.minimum_maker_lots(100, 0), Ok(5));
    assert_eq!(c.minimum_maker_lots(100, 4), Ok(2));
    assert_eq!(c.minimum_maker_lots(100, 5), Ok(5));
    assert_eq!(c.maker_reduce_only(100, 4), Ok(true));
    assert_eq!(c.maker_reduce_only(100, 10), Ok(false));
    for q in [2, 5, 102] { assert!(c.maker_reduce_only(100, q).is_err()); }
    c.capabilities.reduce_only_limit = false;
    assert!(c.maker_reduce_only(100, 4).is_err());
    assert_eq!(c.minimum_maker_lots(100, 4), Ok(5));
}
