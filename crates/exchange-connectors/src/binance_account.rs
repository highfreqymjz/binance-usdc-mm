//! Binance USD-M account snapshots for linear, single-market accounting.
//! Multi-collateral FX, hedge mode, external positions and inexact conversion
//! fail closed instead of inheriting unproven account-mode assumptions.
use crate::{Result, decimal, execution::Binding, hash};
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub(crate) const SNAPSHOT_CHANGED: &str =
    "account and position snapshots disagree; re-read required";

/// Validate Binance's account quantitative-trading status response
/// (`GET /fapi/v1/apiTradingStatus`): `{"indicators": {KEY: [{"isLocked":
/// bool, ...}]}, "updateTime": ms}`, where KEY is a symbol or `ACCOUNT` and
/// an unrestricted account has empty `indicators`. Locked when any listed
/// indicator is locked; a malformed entry fails closed.
pub(crate) fn api_trading_status(raw: &[u8]) -> Result<bool> {
    let value: Value = serde_json::from_slice(raw)
        .map_err(|_| "invalid Binance apiTradingStatus JSON")?;
    let indicators = value["indicators"]
        .as_object()
        .ok_or("Binance apiTradingStatus omitted the indicators object")?;
    let mut locked = false;
    for entries in indicators.values() {
        for entry in entries
            .as_array()
            .ok_or("Binance apiTradingStatus indicator list is not an array")?
        {
            locked |= entry["isLocked"]
                .as_bool()
                .ok_or("Binance apiTradingStatus indicator omitted boolean isLocked")?;
        }
    }
    Ok(locked)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Observation {
    pub position: i64,
    pub wallet: i128,
    pub equivalent_cash: i128,
    /// Bound, in money atoms, on `equivalent_cash`'s distance from the exact
    /// value (`mm_core::recovery::Snapshot::equivalent_cash_tolerance`).
    pub equivalent_cash_tolerance: i128,
    pub equity: i128,
    pub free_margin: i128,
    /// The bound position's own equity when it is margined in isolation
    /// (`mm_core::engine::AccountHealth::position_equity`); None when the
    /// account's equity margins it.
    #[serde(default)]
    pub position_equity: Option<i128>,
    pub evidence_hashes: Vec<String>,
}
fn money_text(v: &Value) -> Result<String> {
    match v {
        Value::String(s) => Ok(s.clone()),
        Value::Number(n) => Ok(n.to_string()),
        _ => Err("missing account money field".into()),
    }
}
/// A wallet amount in money atoms, rounded to the nearest atom when the
/// venue reports more decimals (neither venue documents a precision for
/// these fields), and the atoms of tolerance that adds: 1 when rounded.
fn wallet_money(text: &str, scale: u8) -> Result<(i128, i128)> {
    let (atoms, residual) = mm_core::rounded_atoms(text, scale)?;
    Ok((atoms, i128::from(residual != 0)))
}

/// A corroborating ORDER delta is not a health grant. Reject partial or
/// unrelated balances/positions rather than treating omitted rows as zero.
pub(crate) fn corroborates_fill(
    binding: &Binding,
    state: &mm_core::engine::State,
    update: &crate::private::AccountUpdate,
) -> Result<bool> {
    let c = &binding.contract;
    let (Some([b]), Some([p])) = (update.balances.as_deref(), update.positions.as_deref()) else { return Ok(false) };
    fn money(text: &Option<String>) -> Result<&str> {
        text.as_deref().ok_or_else(|| "missing account money field".into())
    }
    if update.reason.as_deref() != Some("ORDER") || b.asset.as_deref() != Some(c.identity.settlement_currency.as_str())
        || p.symbol.as_deref() != Some(c.identity.instrument.as_str())
        || p.position_side.as_deref() != Some("BOTH") || p.margin_type.as_deref() != Some("isolated")
        || mm_core::nearest_atoms(money(&b.change)?, 18)? != 0
        || state.health.is_some() || !state.position_confirmed || state.ledger.missing_fees() != 0
    { return Ok(false); }
    let quantity = mm_core::atoms(p.amount.as_deref().ok_or("missing exact decimal")?, c.units().quantity_decimals)?;
    if quantity != state.ledger.position { return Ok(false); }
    let (wallet, wt) = wallet_money(money(&b.wallet)?, c.money_decimals)?;
    let (entry, et) = entry_notional(binding, quantity, || Ok(money(&p.entry_price)?.to_owned()))?;
    Ok(wallet >= 0 && wallet.checked_sub(entry).zip(wt.checked_add(et)).is_some_and(|(cash, tolerance)| {
        mm_core::recovery::equivalent_cash_agrees(state, c.money_decimals, cash, tolerance)
    }))
}
/// An equity or free-margin amount rounded down to the atom when finer, so
/// the resources the risk checks see are never overstated.
fn resource_money(v: &Value, scale: u8) -> Result<i128> {
    let (atoms, residual) = mm_core::rounded_atoms(&money_text(v)?, scale)?;
    Ok(if residual < 0 { atoms - 1 } else { atoms })
}
/// Relative bound on the venue's average entry price: `2^-AVERAGE_PRICE_BITS`
/// of the notional. The venue reports the average as a JSON number,
/// so it is at best the double nearest the true average (2^-53 relative)
/// and may carry the rounding of the venue's own averaging;
/// 2^-40 leaves room for 2^13 such roundings. An assumption, not documented.
const AVERAGE_PRICE_BITS: u32 = 40;
/// The entry notional `position * average entry * multiplier` in money atoms,
/// rounded to the nearest atom, and a bound in atoms on its distance from
/// the notional at the true average: 1 atom for the rounding (at most half
/// an atom, plus the average read to 18 decimals), 1 atom of margin, and
/// `|notional| / 2^AVERAGE_PRICE_BITS` for the average itself. The account's
/// equivalent cash (wallet minus this notional) is what reconciliation
/// compares with the ledger's cash (`Snapshot::equivalent_cash_tolerance`):
/// the ledger books each fill at its exact price, so wallet minus the
/// position at the true average entry equals the ledger's cash.
fn entry_notional(
    binding: &Binding,
    position: i64,
    entry: impl FnOnce() -> Result<String>,
) -> Result<(i128, i128)> {
    if position == 0 {
        return Ok((0, 0));
    }
    let c = &binding.contract;
    let price = mm_core::nearest_atoms(&entry()?, 18)?;
    if price <= 0 {
        return Err("invalid average entry price".into());
    }
    let mut numerator = [
        price,
        i128::from(position),
        c.multiplier_numerator,
        10i128.pow(u32::from(c.money_decimals)),
    ];
    let mut denominator = [
        10i128.pow(18),
        10i128.pow(u32::from(c.units().quantity_decimals)),
        c.multiplier_denominator,
    ];
    fn gcd(mut a: i128, mut b: i128) -> i128 {
        a = a.abs();
        b = b.abs();
        while b != 0 {
            let r = a % b;
            a = b;
            b = r;
        }
        a
    }
    for n in &mut numerator {
        for d in &mut denominator {
            let g = gcd(*n, *d);
            *n /= g;
            *d /= g;
        }
    }
    let n = numerator.into_iter().try_fold(1i128, |a, b| {
        a.checked_mul(b).ok_or("entry valuation overflow")
    })?;
    let d = denominator
        .into_iter()
        .try_fold(1i128, |a, b| a.checked_mul(b).ok_or("entry unit overflow"))?;
    if d <= 0 {
        return Err("invalid entry valuation unit".into());
    }
    let (q, r) = (n / d, n % d);
    let notional = if r.unsigned_abs() * 2 >= d.unsigned_abs() {
        q + r.signum()
    } else {
        q
    };
    let tolerance = (notional.unsigned_abs() >> AVERAGE_PRICE_BITS)
        .checked_add(2)
        .and_then(|t| i128::try_from(t).ok())
        .ok_or("entry tolerance overflow")?;
    Ok((notional, tolerance))
}
fn validated_positions(binding: &Binding, positions_raw: &[u8]) -> Result<Value> {
    binding.validate()?;
    let positions: Value =
        serde_json::from_slice(positions_raw).map_err(|_| "invalid position JSON")?;
    let mut bound_seen = false;
    for row in positions.as_array().ok_or("missing Binance positions")? {
        if row["symbol"].as_str() == Some(&binding.contract.identity.instrument) {
            if bound_seen
                || row["positionSide"] != "BOTH"
                || row["marginAsset"].as_str()
                    != Some(&binding.contract.identity.settlement_currency)
            {
                return Err("unsupported hedge/margin position mode".into());
            }
            bound_seen = true;
        } else if decimal(
            &row["positionAmt"],
            binding.contract.units().quantity_decimals,
        )? != 0
        {
            return Err("external position in dedicated Binance account".into());
        }
    }
    Ok(positions)
}

#[cfg(test)]
mod trading_status_tests {
    use super::api_trading_status;

    #[test]
    fn api_trading_status_reads_every_indicator_lock() {
        assert!(!api_trading_status(br#"{"indicators":{},"updateTime":1}"#).unwrap());
        assert!(!api_trading_status(
            br#"{"indicators":{"SOLUSDC":[{"isLocked":false,"indicator":"UFR"}]}}"#
        )
        .unwrap());
        assert!(api_trading_status(
            br#"{"indicators":{"ACCOUNT":[{"isLocked":true,"indicator":"TMV"}]}}"#
        )
        .unwrap());
        assert!(api_trading_status(br#"{"isLocked":false}"#).is_err());
        assert!(api_trading_status(br#"{"indicators":{"ACCOUNT":[{"isLocked":"false"}]}}"#).is_err());
    }
}

pub(crate) fn position_mode(binding: &Binding, positions_raw: &[u8]) -> Result<()> {
    validated_positions(binding, positions_raw).map(|_| ())
}

pub fn decode(binding: &Binding, account_raw: &[u8], positions_raw: &[u8]) -> Result<Observation> {
    binding.validate()?;
    let account: Value = serde_json::from_slice(account_raw).map_err(|_| "invalid account JSON")?;
    let positions = validated_positions(binding, positions_raw)?;
    let c = &binding.contract;
    let (position, entry, wallet, equity, free_margin, position_equity) = {
        // `/fapi/v3/account` (Account-Information-V3) has no permission,
        // position-mode or margin-type fields; those are proven by
        // `binance_mode` from accountConfig and symbolConfig.
        let mut account_position = None;
        for other in account["positions"]
            .as_array()
            .ok_or("missing account positions")?
        {
            let quantity = decimal(&other["positionAmt"], c.units().quantity_decimals)?;
            if other["symbol"].as_str() != Some(&c.identity.instrument) {
                if quantity != 0 {
                    return Err("external position in dedicated Binance account".into());
                }
            } else {
                if other["positionSide"] != "BOTH" {
                    return Err("unsupported hedge position mode".into());
                }
                if account_position.replace(quantity).is_some() {
                    return Err("duplicate bound position in account".into());
                }
            }
        }
        // The cash compared with the ledger is the settlement asset's
        // `walletBalance` in `assets` of `/fapi/v3/account`, not the
        // position's `isolatedWallet`. From the documentation:
        // - Account-Information-V3 lists, per quote asset ("For assets
        //   that are quote assets, USDT/USDC/BTC"), `walletBalance`
        //   ("wallet balance") beside `crossWalletBalance`; in the
        //   single-asset example without an isolated position both are
        //   equal. ACCOUNT_UPDATE carries the same pair (`wb` "Wallet
        //   Balance", `cw` "Cross Wallet Balance") and, per position,
        //   `iw` "Isolated Wallet (if isolated position)": the isolated
        //   wallet is the part of the asset's wallet set aside for one
        //   isolated position, not the account's cash. It is 0 when flat
        //   and moves when margin moves between wallets
        //   (`MARGIN_TRANSFER`), which changes no cash.
        // - ACCOUNT_UPDATE's `bc` is the "Balance Change except PnL and
        //   Commission", so the wallet balance does change with realized
        //   PnL and commission; a FUNDING_FEE "changes ... the user's
        //   balance" and is pushed as a balance (`B`) update.
        // So `walletBalance` = cash at start + transfers + realized PnL -
        // commissions + funding + other income of this asset, and
        // `walletBalance - position * entryPrice` is the ledger's cash
        // (fills booked at their prices and fees, every other income row
        // booked as a cash event by `binance_history_facts::cash`). Rebates
        // (COMMISSION_REBATE, API_REBATE) are taken to be paid into this
        // wallet because they appear in this account's income history;
        // the documentation does not say so. If any of this is wrong the
        // amounts disagree and recovery stops for reconciliation.
        // Positions of other symbols are refused above, so no other
        // symbol's PnL moves this asset's wallet. Not verified against
        // the live venue.
        // https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/Account-Information-V3
        // https://developers.binance.com/docs/derivatives/usds-margined-futures/user-data-streams/Event-Balance-and-Position-Update
        let mut assets = account["assets"]
            .as_array()
            .ok_or("missing account assets")?
            .iter()
            .filter(|a| a["asset"].as_str() == Some(&c.identity.settlement_currency));
        let asset = assets
            .next()
            .ok_or("settlement asset missing from account")?;
        if assets.next().is_some() {
            return Err("duplicate settlement asset in account".into());
        }
        // Position-Information-V3 returns "only symbol that has position
        // or open orders": no row for the bound symbol is the flat
        // position (a fresh, idle account answers `[]`). A row for
        // another symbol is refused like an account position there.
        // https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/Position-Information-V3
        let row = positions
            .as_array()
            .ok_or("missing Binance positions")?
            .iter()
            .find(|row| row["symbol"].as_str() == Some(&c.identity.instrument));
        let (position, entry) = match row {
            Some(row) => (
                decimal(&row["positionAmt"], c.units().quantity_decimals)?,
                row["entryPrice"].clone(),
            ),
            None => (0, Value::Null),
        };
        // Separate REST snapshots must agree before their cash and quantity
        // can be combined. A missing risk row does not erase a position
        // still present in the account response.
        if account_position.unwrap_or(0) != position {
            return Err(SNAPSHOT_CHANGED.into());
        }
        // `binance_mode` proves the bound symbol ISOLATED with auto-add
        // off: the venue liquidates the position when its isolated
        // wallet plus unrealized PnL falls to maintenance, whatever the
        // rest of the asset's wallet holds. Position-Information-V3
        // gives both per position (`isolatedWallet`, `unRealizedProfit`;
        // ACCOUNT_UPDATE's `iw` "Isolated Wallet (if isolated
        // position)" and `up` "Unrealized PnL"). Each is rounded down,
        // so the sum is never overstated; an open position without them
        // is refused. Not verified against the live venue.
        let floor = |v: &Value| resource_money(v, c.money_decimals);
        let position_equity = match row {
            Some(row) if position != 0 => floor(&row["isolatedWallet"])?
                .checked_add(floor(&row["unRealizedProfit"])?)
                .ok_or("isolated equity overflow")?,
            _ => 0,
        };
        let wallet = wallet_money(&money_text(&asset["walletBalance"])?, c.money_decimals)?;
        // Equity is the asset's `marginBalance` ("margin balance": the
        // wallet plus unrealized PnL); free margin its `availableBalance`
        // ("available balance"), never above equity. Both rounded down.
        let equity = floor(&asset["marginBalance"])?;
        let free = floor(&asset["availableBalance"])?.min(equity);
        (position, entry, wallet, equity, free, Some(position_equity))
    };
    let ((wallet, wallet_tolerance), equity, free_margin) = (wallet, equity, free_margin);
    if equity < 0 || free_margin < 0 || wallet < 0 {
        return Err("negative or invalid available account resources".into());
    }
    let (notional, notional_tolerance) = entry_notional(binding, position, || money_text(&entry))?;
    let equivalent_cash = wallet
        .checked_sub(notional)
        .ok_or("economic account cash overflow")?;
    let equivalent_cash_tolerance = wallet_tolerance
        .checked_add(notional_tolerance)
        .ok_or("account tolerance overflow")?;
    Ok(Observation {
        position,
        wallet,
        equivalent_cash,
        equivalent_cash_tolerance,
        equity,
        free_margin,
        position_equity,
        evidence_hashes: vec![hash(account_raw), hash(positions_raw)],
    })
}

/// The Binance account modes this accounting supports, from
/// `GET /fapi/v1/accountConfig` and `GET /fapi/v1/symbolConfig?symbol=`:
/// trading allowed, one-way position mode, single-asset margin, and the bound
/// symbol isolated with auto-add margin off. Anything else, or a missing
/// field, refuses. Returns the evidence hashes.
/// <https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/Account-Config>,
/// <https://developers.binance.com/docs/derivatives/usds-margined-futures/account/rest-api/Symbol-Config>
pub fn binance_mode(
    binding: &Binding,
    account_config_raw: &[u8],
    symbol_config_raw: &[u8],
) -> Result<Vec<String>> {
    account_mode(binding, account_config_raw)?;
    symbol_mode(binding, symbol_config_raw)?;
    Ok(vec![hash(account_config_raw), hash(symbol_config_raw)])
}

pub(crate) fn account_mode(binding: &Binding, account_config_raw: &[u8]) -> Result<()> {
    binding.validate()?;
    let account: Value =
        serde_json::from_slice(account_config_raw).map_err(|_| "invalid account config JSON")?;
    if account["canTrade"] != true {
        return Err("Binance account cannot trade".into());
    }
    let dual_side = match binding.contract.account_policy.position_mode {
        mm_core::contracts::PositionMode::OneWay => false,
    };
    if account["dualSidePosition"] != dual_side {
        return Err("account position mode differs from the account policy (one-way)".into());
    }
    if account["multiAssetsMargin"] != false {
        return Err("Binance multi-assets margin mode unsupported".into());
    }
    Ok(())
}

pub(crate) fn symbol_mode(binding: &Binding, symbol_config_raw: &[u8]) -> Result<()> {
    binding.validate()?;
    let symbols: Value =
        serde_json::from_slice(symbol_config_raw).map_err(|_| "invalid symbol config JSON")?;
    let instrument = &binding.contract.identity.instrument;
    let mut rows = symbols
        .as_array()
        .ok_or("missing symbol config array")?
        .iter()
        .filter(|r| r["symbol"].as_str() == Some(instrument));
    let row = rows
        .next()
        .ok_or("bound symbol missing from symbol config")?;
    if rows.next().is_some() {
        return Err("duplicate symbol config".into());
    }
    // The account must be exactly as the account policy states; it sets
    // the initial-margin rate every consumer derives. Re-read on every
    // account-health grant, so an external change stops new risk at once.
    // Nothing here (or anywhere) sends a request that changes the account.
    let policy = &binding.contract.account_policy;
    let margin = match policy.margin_mode {
        mm_core::contracts::MarginMode::Isolated => "ISOLATED",
    };
    if row["marginType"] != margin {
        return Err(format!("account policy requires {margin} margin on the bound symbol"));
    }
    let auto_add = match &row["isAutoAddMargin"] {
        Value::Bool(value) => Some(*value),
        Value::String(value) if value == "false" => Some(false),
        Value::String(value) if value == "true" => Some(true),
        _ => None,
    };
    if auto_add != Some(policy.auto_add_margin) {
        return Err("account auto-add margin differs from the account policy".into());
    }
    let leverage = row["leverage"]
        .as_u64()
        .filter(|value| *value > 0)
        .ok_or("missing or invalid symbol leverage")?;
    if leverage != u64::from(policy.leverage) {
        return Err(format!(
            "account leverage {leverage}x differs from the account policy {}x",
            policy.leverage
        ));
    }
    Ok(())
}

#[cfg(test)]
mod capital_rig_tests {
    //! #410 capital counterexamples on a real Core through the production
    //! session (`engine_rig`). Rig contract: tick = lot = 1, money in whole
    //! atoms, leverage 1, no maintenance or exit reserve, so one lot at the
    //! Mark 101 needs 101 of margin. Every amount is a test fixture, not a
    //! production authorization.
    use crate::engine_rig::{MARKET_MS, Rig, RigResult, mandate};
    use mm_core::risk::{CapitalAuthorization, RiskMandate};

    const RECONCILED_NS: u64 = 1_044_000_000;
    const HEALTH_NS: u64 = 1_045_000_000;
    const NOW_NS: u64 = 1_046_000_000;

    /// A reconciled flat account with venue equity and free margin read at
    /// the Mark 101, under `mandate`.
    fn funded(name: &str, mandate: RiskMandate, equity: i128, free: i128) -> RigResult<Rig> {
        let mut rig = Rig::with_mandate(name, mandate)?;
        rig.standard_market()?;
        let cash = rig.engine.state().ledger.cash_product_atoms;
        let report = rig.reconcile_private(RECONCILED_NS - 500_000, RECONCILED_NS, 0, cash)?;
        assert!(report.issues.is_empty(), "{:?}", report.issues);
        rig.account_health(HEALTH_NS, 1_000_000_000, 101, equity, free, None)?;
        assert!(rig.engine.state().position_confirmed);
        Ok(rig)
    }

    fn funded_lots(rig: &Rig) -> RigResult<i64> {
        let (lattice, _) = rig.engine.state().funded_continuation_domain(NOW_NS, 100)?;
        assert_eq!(-*lattice.start(), *lattice.end(), "both sides are authorized");
        Ok(*lattice.end())
    }

    /// The funded domain follows the capital basis: account equity 1000
    /// funds ⌊1000/101⌋ = 9 lots; a dedicated 505 caps it at 5 although the
    /// account holds 1000; protected equity 101 inside that dedication
    /// leaves 404 → 4; free margin 303 binds at 3 whatever the equity.
    #[test]
    fn the_capital_basis_and_protection_bound_the_funded_domain() -> RigResult {
        assert_eq!(funded_lots(&funded("equity", mandate(), 1_000, 1_000)?)?, 9);
        let dedicated = RiskMandate { capital_authorization: CapitalAuthorization::DedicatedAmount(505), ..mandate() };
        assert_eq!(funded_lots(&funded("dedicated", dedicated.clone(), 1_000, 1_000)?)?, 5);
        let protected = RiskMandate {
            protected_product_atoms: 101, loss_reference_equity_product_atoms: 200, ..dedicated
        };
        assert_eq!(funded_lots(&funded("protected", protected, 1_000, 1_000)?)?, 4);
        assert_eq!(funded_lots(&funded("free", mandate(), 1_000, 303)?)?, 3);
        Ok(())
    }

    /// Consumed loss ratchets and is never replenished: a Funding cost of
    /// 15 against the maximum loss 10 consumes 15 and latches the budget
    /// halt; a deposit of 100 (capital, not trading wealth) and a later
    /// Funding receipt of 20 leave the consumed loss at 15.
    #[test]
    fn a_deposit_or_later_gain_does_not_restore_consumed_loss() -> RigResult {
        let mut rig = funded("loss", mandate(), 1_000, 1_000)?;
        assert_eq!(rig.engine.state().safety.consumed_loss, 0);
        let mut clock = NOW_NS;
        let mut step = |rig: &mut Rig, reason: &str, wallet: &str, change: &str| -> RigResult {
            clock += 10_000_000;
            rig.cash(MARKET_MS + clock / 1_000_000, reason, wallet, change, clock)?;
            let cash = rig.engine.state().ledger.cash_product_atoms;
            rig.reconcile_private(clock + 1_000_000, clock + 2_000_000, 0, cash)?;
            rig.account_health(clock + 3_000_000, 1_000_000_000, 101, 1_000, 1_000, None)?;
            Ok(())
        };
        step(&mut rig, "FUNDING_FEE", "985", "-15")?;
        assert_eq!(rig.engine.state().safety.consumed_loss, 15);
        assert!(rig.engine.state().halted.contains("risk_budget_exceeded"));
        step(&mut rig, "DEPOSIT", "1085", "100")?;
        assert_eq!(rig.engine.state().safety.consumed_loss, 15);
        step(&mut rig, "FUNDING_FEE", "1105", "20")?;
        assert_eq!(rig.engine.state().safety.consumed_loss, 15);
        assert!(rig.engine.state().check_risk(clock + 3_500_000).is_err());
        Ok(())
    }

    /// A late fee locks new risk, and only the fee: every Post of a quoting
    /// decision acknowledged (`NEW`, no Attempt left outstanding), then one
    /// lot executed and reported without its fee (`TRADE_LITE`). With the
    /// fee missing the venue's account facts cannot be committed (`Event::
    /// Health` refuses a ledger with a missing fee) and the risk gate
    /// refuses. The control differs only by the fee booked on the same
    /// trade id: the same account facts at the new position commit and the
    /// gate admits.
    #[test]
    fn a_fill_awaiting_its_fee_refuses_new_risk() -> RigResult {
        let (mut rig, _, now) = crate::engine_rig::quoting_rig("late-fee")?;
        assert!(rig.engine.state().check_risk(now).is_ok(), "the quoting cut admits risk");
        let (_, posts) = crate::engine_rig::decide_and_attempt(&mut rig, now)?;
        let ms = MARKET_MS + 60;
        for (index, &(_, order_id, side, price, lots)) in posts.iter().enumerate() {
            let exchange_id = 9_101 + index as u64;
            rig.order_update(ms, order_id, exchange_id, side, &price.to_string(), &lots.to_string(), "0", "NEW", "NEW",
                None, now + 1_000_000 + index as u64)?;
        }
        let &(_, order_id, side, price, lots) = posts.first().ok_or("no Post was decided")?;
        let (price, total) = (price.to_string(), lots.to_string());
        rig.trade_lite(ms + 1, order_id, 9_101, side, "1", &price, 91, now + 2_000_000)?;
        assert_eq!(rig.engine.state().ledger.missing_fees(), 1);
        assert_eq!(rig.engine.state().ledger.position.abs(), 1);
        assert!(rig.account_health(now + 3_000_000, 60_000_000_000, 101, 10_000, 10_000, None).is_err(),
            "account facts cannot be committed over a missing fee");
        assert!(rig.engine.state().check_risk(now + 3_500_000).is_err());
        // Control: the fee of the same trade booked, nothing else changed.
        let status = if lots > 1 { "PARTIALLY_FILLED" } else { "FILLED" };
        rig.order_update(ms + 2, order_id, 9_101, side, &price, &total, "1", "TRADE", status,
            Some((91, "1", &price, Some("0"))), now + 4_000_000)?;
        assert_eq!(rig.engine.state().ledger.missing_fees(), 0);
        rig.account_health(now + 5_000_000, 60_000_000_000, 101, 10_000, 10_000, None)?;
        rig.engine.state().check_risk(now + 5_500_000)?;
        Ok(())
    }

    /// The authorized stress loss limit is part of the legal domain of the
    /// decision: the live legal check previews each plan (`preview_plan` →
    /// `activate_maker_order` → `check_risk` → `FundedExposureBase::check`),
    /// the stressed Post is abandoned there, and the candidate is omitted
    /// with that reason (`prepare_validated` reports the abandoned command's
    /// evidence as an illegal execution prefix). A
    /// 10% Mark move at 101 is ⌈10.1⌉ = 11 atoms: a buy at 100 loses 10 per
    /// lot at the stressed Mark 90 (a sell at 102 loses 10 at 112), above
    /// the limit 5. The control is the same quoting rig without the
    /// scenario, whose decision selects its Posts.
    #[test]
    fn the_stress_loss_limit_refuses_quotes_it_cannot_cover() -> RigResult {
        use mm_core::joint::control::Action;
        let decide = |rig: &Rig, now: u64| -> RigResult<mm_core::engine::DecisionRecord> {
            let (state, cut) = rig.engine.shared_cut()?;
            Ok(state.decide(now, cut, |_| Ok(()))?)
        };
        let posts = |record: &mm_core::engine::DecisionRecord| record.plan.commands.iter()
            .filter(|command| matches!(command.action, Action::Post { .. })).count();
        let (free, _, now) = crate::engine_rig::quoting_rig("stress-free")?;
        assert!(posts(&decide(&free, now)?) > 0, "without a stress scenario the rig quotes");
        let (stressed, _, now) = crate::engine_rig::quoting_rig_with("stress-bound", |mandate| {
            mandate.operating.as_mut().expect("quoting authorization").operating_stress =
                Some(mm_core::risk::OperatingStress { price_move_bps: 1_000, maximum_incremental_loss_product_atoms: 5 });
        })?;
        let record = decide(&stressed, now)?;
        assert_eq!(posts(&record), 0, "{:?}", record.plan.commands);
        assert!(record.decision.omissions.iter()
            .any(|omission| omission.reason().contains("contingent loss exceeds authorized resources")),
            "{:?}", record.decision.omissions.iter().map(|omission| omission.reason()).collect::<Vec<_>>());
        Ok(())
    }
}

/// "Switching the command protocol does not change the account's rules"
/// (#410): a durable Core command's ws-fapi request
/// (`command_link::ws_request`; a quote and an amendment have no REST form,
/// a protective cancel and a disposal only it), checked against literals
/// from the decision and the contract; the same venue answers, read back
/// through REST's rules (`execution::receipt_of`) and ws-fapi's
/// (`command_link::ws_receipt`), give the same receipts and the same
/// unknowns.
#[cfg(test)]
mod protocol_counterexamples {
    use crate::command_link::{UNKNOWN_PREFIX, ws_receipt, ws_request};
    use crate::engine_rig::{MARKET_MS, RigResult, decide_and_attempt, quoting_rig};
    use crate::execution::{command_parameters, receipt_of};
    use crate::network::command::{CommandEvent, UnknownCause, WsMethod};
    use mm_core::engine::{Event, Receipt, State};
    use mm_core::joint::control::{Action, Command};
    use std::collections::BTreeMap;

    fn rest_answer(status: u16, body: serde_json::Value) -> crate::rest::Response {
        crate::rest::Response {
            complete: true, status, body: serde_json::to_vec(&body).unwrap(), retry_after_seconds: None,
            counters: BTreeMap::new(), derived: None,
        }
    }

    fn rejected(id: u64, status: u16, code: i64) -> CommandEvent {
        CommandEvent::Rejected {
            epoch: 0, request_id: "0-1".into(), command_id: id, attempt: 1, receive_ns: 1, status, code,
            msg: "refused".into(), rate_limits: Vec::new(), after_unknown: false,
        }
    }

    fn accepted(id: u64, result: serde_json::Value) -> CommandEvent {
        CommandEvent::Accepted {
            epoch: 0, request_id: "0-1".into(), command_id: id, attempt: 1, receive_ns: 1, result,
            rate_limits: Vec::new(), after_unknown: false,
        }
    }

    /// The receipt's booked content (its evidence hash names the bytes of
    /// the transport it came by).
    fn booked(receipt: &Receipt) -> (String, Option<String>, i64, i64, bool, Option<u64>) {
        (format!("{:?}", receipt.outcome), receipt.rejection_rule.clone(), receipt.total, receipt.filled,
            receipt.terminal, receipt.placed_ms)
    }

    /// The venue's order of `params` (a place or a modify) as it reports it.
    fn order(params: &BTreeMap<String, String>, client_id: &str, ms: u64) -> serde_json::Value {
        serde_json::json!({
            "orderId": 9_101, "symbol": params["symbol"], "positionSide": "BOTH", "status": "NEW",
            "clientOrderId": client_id, "price": params["price"], "origQty": params["quantity"],
            "executedQty": "0", "side": params["side"], "type": "LIMIT", "timeInForce": "GTX",
            "time": ms, "updateTime": ms,
        })
    }

    /// The same Post on both transports, and its answers.
    #[test]
    fn a_gtx_post_is_the_same_order_and_the_same_receipts_on_both_transports() -> RigResult {
        let (mut rig, _, now) = quoting_rig("protocol-post")?;
        let (_, posts) = decide_and_attempt(&mut rig, now)?;
        let &(id, order_id, _, price, lots) = posts.iter().find(|post| post.2 == "BUY").ok_or("no buy Post")?;
        let state: &State = rig.engine.state();
        let binding = rig.binding();
        let command = state.commands.get(&id).ok_or("Post not durable")?.command.clone();
        let parameters = command_parameters(binding, state, &command)?;
        // The ws request as prepare makes it: a LIMIT GTX buy of the decided
        // lots at the decided price, under the order's own client id,
        // acknowledged only. The literals come from the decision and the
        // contract units (the rig's: integral atoms, no decimals).
        let units = *binding.contract.units();
        assert_eq!((units.price_decimals, units.quantity_decimals), (0, 0));
        let (price, lots) = (price * units.tick, lots * units.lot);
        match crate::execution::prepare(binding, state, &command)? {
            crate::execution::Wire::Ws { method, params } => {
                assert_eq!(method, WsMethod::Place);
                for (field, value) in [
                    ("type", "LIMIT".to_string()), ("timeInForce", "GTX".to_string()), ("side", "BUY".to_string()),
                    ("price", price.to_string()), ("quantity", lots.to_string()),
                    ("newClientOrderId", binding.client_id(order_id)?), ("newOrderRespType", "ACK".to_string()),
                    ("symbol", binding.contract.identity.instrument.clone()),
                ] {
                    assert_eq!(params.get(field), Some(&value), "{field}");
                }
            }
            crate::execution::Wire::Rest(wire) => return Err(format!("an ordinary Post went by REST: {wire:?}").into()),
        }
        let (method, ws) = ws_request(binding, state, &command)?.ok_or("an ordinary Post goes by ws-fapi")?;
        // LIMIT, GTX, the same price, quantity (decimal strings) and client
        // order id as the venue's order parameters; the ws request only asks
        // for the acknowledgement. (A quote has no REST form since #835.)
        assert_eq!((method, ws.get("newOrderRespType").map(String::as_str)), (WsMethod::Place, Some("ACK")));
        let client_id = binding.client_id(order_id)?;
        // A GTX that would execute at once (-5022): refused on both, never
        // turned into a taker order.
        let rest_refusal = receipt_of(binding, state, id, &rest_answer(400, serde_json::json!({ "code": -5022, "msg": "refused" })), "rest")?;
        let ws_refusal = ws_receipt(binding, state, id, Some(rejected(id, 400, -5022)))?;
        assert_eq!(booked(&rest_refusal), booked(&ws_refusal));
        assert_eq!(rest_refusal.rejection_rule.as_deref(), Some("binance:-5022"));
        // The overload refusal of a new order (-1008, 503) likewise.
        let rest_throttle = receipt_of(binding, state, id, &rest_answer(503, serde_json::json!({ "code": -1008, "msg": "overload" })), "rest")?;
        let ws_throttle = ws_receipt(binding, state, id, Some(CommandEvent::Throttled {
            epoch: 0, request_id: "0-1".into(), command_id: id, attempt: 1, receive_ns: 1, status: 503, code: -1008,
            rate_limits: Vec::new(), after_unknown: false,
        }))?;
        assert_eq!(booked(&rest_throttle), booked(&ws_throttle));
        // An acceptance: the same order, the same receipt.
        let venue = order(&parameters, &client_id, MARKET_MS + 60);
        let rest_accept = receipt_of(binding, state, id, &rest_answer(200, venue.clone()), "rest")?;
        let ws_accept = ws_receipt(binding, state, id, Some(accepted(id, venue)))?;
        assert_eq!(booked(&rest_accept), booked(&ws_accept));
        // No answer the outcome rules can read: unknown on both, so the
        // command stays unknown until reconciliation proves it (nothing is
        // resent, nothing falls back to the other transport).
        let incomplete = crate::rest::Response { complete: false, ..rest_answer(200, serde_json::json!({})) };
        assert!(receipt_of(binding, state, id, &incomplete, "rest").is_err());
        for cause in [UnknownCause::DeadlinePassed, UnknownCause::EpochEnded, UnknownCause::Timeout(-1007)] {
            let unknown = ws_receipt(binding, state, id, Some(CommandEvent::Unknown {
                epoch: 0, request_id: "0-1".into(), command_id: id, attempt: 1, cause,
            }));
            assert!(unknown.is_err_and(|reason| reason.starts_with(UNKNOWN_PREFIX)));
        }
        assert!(ws_receipt(binding, state, id, None).is_err_and(|reason| reason.starts_with(UNKNOWN_PREFIX)));
        Ok(())
    }

    /// The same amendment on both transports: the same parameters (price and
    /// quantity, the original client order id, the modify id), and the
    /// venue's answers read the same — in particular a modify the venue may
    /// have turned into a cancellation (a GTX that would execute, -5022) is
    /// unknown on both, and the order is queried, not assumed live. The
    /// venue requeues a modified order on both transports
    /// (`amend_loses_priority`, a contract capability, not a transport one).
    #[test]
    fn an_amendment_is_the_same_on_both_transports() -> RigResult {
        let (mut rig, _, now) = quoting_rig("protocol-amend")?;
        let (_, posts) = decide_and_attempt(&mut rig, now)?;
        let &(post_id, _, _, price, lots) = posts.iter().find(|post| post.2 == "BUY").ok_or("no buy Post")?;
        let binding = rig.binding().clone();
        assert!(binding.contract.capabilities.amend_loses_priority);
        let mut state: State = rig.engine.state().clone();
        let post = state.commands.get(&post_id).ok_or("Post not durable")?.clone();
        let Action::Post { key, .. } = post.command.action else { return Err("not a Post".into()) };
        // A durable amendment of the Post's order, one tick lower.
        let id = state.commands.keys().next_back().copied().unwrap_or(0) + 1;
        let command = Command {
            id, after_ack: Vec::new(),
            action: Action::Amend { key, new_generation: key.generation + 1, price: price - 1, total_lots: lots },
        };
        let mut intent = post.clone();
        intent.command = command.clone();
        state.commands.insert(id, intent);
        let (method, ws) = ws_request(&binding, &state, &command)?.ok_or("an ordinary amendment goes by ws-fapi")?;
        assert_eq!(method, WsMethod::Modify);
        // Literals from the decision and the contract units (one tick lower).
        let units = *binding.contract.units();
        assert_eq!((units.price_decimals, units.quantity_decimals), (0, 0));
        for (field, value) in [
            ("price", ((price - 1) * units.tick).to_string()), ("quantity", (lots * units.lot).to_string()), ("side", "BUY".to_string()),
            ("origClientOrderId", binding.client_id(key.id)?), ("modifyId", id.to_string()),
        ] {
            assert_eq!(ws.get(field), Some(&value), "{field}");
        }
        assert_eq!(ws["origClientOrderId"], binding.client_id(key.id)?);
        // -5022 on a modify may have cancelled the order: unknown on both.
        assert!(receipt_of(&binding, &state, id, &rest_answer(400, serde_json::json!({ "code": -5022, "msg": "x" })), "rest").is_err());
        assert!(ws_receipt(&binding, &state, id, Some(rejected(id, 400, -5022))).is_err());
        // A modify the venue says it did not make (-5027 nothing to modify):
        // refused on both.
        let rest_refusal = receipt_of(&binding, &state, id, &rest_answer(400, serde_json::json!({ "code": -5027, "msg": "x" })), "rest")?;
        let ws_refusal = ws_receipt(&binding, &state, id, Some(rejected(id, 400, -5027)))?;
        assert_eq!(booked(&rest_refusal), booked(&ws_refusal));
        assert_eq!(rest_refusal.rejection_rule.as_deref(), Some("binance:-5027"));
        Ok(())
    }

    /// The late-fee gate after a ws-fapi acknowledgement is the REST one
    /// (`a_fill_awaiting_its_fee_refuses_new_risk`): the private stream is
    /// the same, so a fill reported first without its fee holds the risk
    /// gate closed until the fee is booked, whichever transport placed the
    /// order. The receipts of both Posts are booked from ws-fapi answers.
    #[test]
    fn the_late_fee_gate_is_the_same_after_a_ws_acknowledgement() -> RigResult {
        let (mut rig, _, now) = quoting_rig("protocol-fee")?;
        let (_, posts) = decide_and_attempt(&mut rig, now)?;
        let ms = MARKET_MS + 60;
        for (index, &(id, order_id, ..)) in posts.iter().enumerate() {
            let binding = rig.binding().clone();
            let state = rig.engine.state().clone();
            let command: Command = state.commands.get(&id).ok_or("Post not durable")?.command.clone();
            let (_, params) = ws_request(&binding, &state, &command)?.ok_or("ws-fapi Post")?;
            let mut venue = order(&params, &binding.client_id(order_id)?, ms);
            venue["orderId"] = serde_json::json!(9_101 + index as u64);
            let receipt = ws_receipt(&binding, &state, id, Some(accepted(id, venue)))?;
            rig.engine.apply(Event::Receipt(receipt))?;
        }
        let &(_, order_id, side, price, lots) = posts.first().ok_or("no Post was decided")?;
        let (price, total) = (price.to_string(), lots.to_string());
        rig.trade_lite(ms + 1, order_id, 9_101, side, "1", &price, 91, now + 2_000_000)?;
        assert_eq!(rig.engine.state().ledger.missing_fees(), 1);
        assert!(rig.engine.state().check_risk(now + 3_500_000).is_err());
        let status = if lots > 1 { "PARTIALLY_FILLED" } else { "FILLED" };
        rig.order_update(ms + 2, order_id, 9_101, side, &price, &total, "1", "TRADE", status,
            Some((91, "1", &price, Some("0"))), now + 4_000_000)?;
        assert_eq!(rig.engine.state().ledger.missing_fees(), 0);
        rig.account_health(now + 5_000_000, 60_000_000_000, 101, 10_000, 10_000, None)?;
        rig.engine.state().check_risk(now + 5_500_000)?;
        Ok(())
    }

    /// Protection never depends on the trading WebSocket (R4 closing line
    /// 12): an economic cancel (one the decision made, with its certificate)
    /// goes by ws-fapi `order.cancel` and is billed as "ws_cancel"; the same
    /// cancel made by protection (no certificate) and a reduce-only disposal
    /// go by REST and are billed as "cancel" and "reduce"; a place and an
    /// amendment are billed the same on either transport. The billing of
    /// each kind's pools, once per command, is `request_budget`'s
    /// `each_command_draws_on_its_pools_once`.
    #[test]
    fn economic_cancels_go_by_ws_and_protection_by_rest() -> RigResult {
        use crate::execution::{Wire, prepare};
        let (mut rig, _, now) = quoting_rig("protocol-route")?;
        let (_, posts) = decide_and_attempt(&mut rig, now)?;
        let &(post_id, _, _, _, lots) = posts.iter().find(|post| post.2 == "BUY").ok_or("no buy Post")?;
        let binding = rig.binding().clone();
        let mut state: State = rig.engine.state().clone();
        let post = state.commands.get(&post_id).ok_or("Post not durable")?.clone();
        assert_eq!(post.cost_kind().0, "place");
        let Action::Post { key, .. } = post.command.action else { return Err("not a Post".into()) };
        let mut next = state.commands.keys().next_back().copied().unwrap_or(0);
        let mut durable = |state: &mut State, action: Action, ordinary: bool| -> Command {
            next += 1;
            let command = Command { id: next, after_ack: Vec::new(), action };
            let mut intent = post.clone();
            intent.command = command.clone();
            if !ordinary {
                intent.decision_certificate = None;
            }
            state.commands.insert(next, intent);
            command
        };
        let economic = durable(&mut state, Action::Cancel { key }, true);
        let protective = durable(&mut state, Action::Cancel { key }, false);
        let reduce = durable(&mut state, Action::Reduce { side: -1, lots, limit: Some(100) }, false);
        let kind = |state: &State, command: &Command| state.commands.get(&command.id).map(|intent| intent.cost_kind().0);
        match prepare(&binding, &state, &economic)? {
            Wire::Ws { method, params } => {
                assert_eq!(method, WsMethod::Cancel);
                assert_eq!(params["origClientOrderId"], binding.client_id(key.id)?);
            }
            Wire::Rest(wire) => return Err(format!("an economic cancel went by REST: {wire:?}").into()),
        }
        assert_eq!(kind(&state, &economic), Some("ws_cancel"));
        match prepare(&binding, &state, &protective)? {
            Wire::Rest(wire) => assert_eq!((wire.method.as_str(), wire.path.as_str()), ("DELETE", "/fapi/v1/order")),
            Wire::Ws { .. } => return Err("a protective cancel went by ws-fapi".into()),
        }
        assert_eq!(kind(&state, &protective), Some("cancel"));
        match prepare(&binding, &state, &reduce)? {
            Wire::Rest(wire) => {
                assert_eq!((wire.method.as_str(), wire.path.as_str()), ("POST", "/fapi/v1/order"));
                assert_eq!(wire.parameters["reduceOnly"], "true");
            }
            Wire::Ws { .. } => return Err("a reduce-only disposal went by ws-fapi".into()),
        }
        assert_eq!(kind(&state, &reduce), Some("reduce"));
        // The production cost of each kind: the configured command costs the
        // Core admits an Attempt by (`Intent::cost_kind`), with the floors
        // `validate_capability_costs` holds them to. A place and an
        // amendment count one order and no weight; an economic cancel one
        // weight in the WebSocket API pool only; a REST cancel one in each
        // weight pool (the venue counts REST order requests against the
        // WebSocket API limit too).
        use mm_core::request_budget::{Costs, Limit, ManagedRequests};
        const REST: &str = "x-mbx-used-weight-1m";
        const ORDERS: &str = "x-mbx-order-count-10s";
        const WS: &str = "ws-fapi-used-weight-1m";
        let costs = |entries: &[(&str, u64)]| -> Costs { entries.iter().map(|(dimension, cost)| (dimension.to_string(), *cost)).collect() };
        let limits = std::collections::BTreeMap::from([
            (REST.to_string(), Limit { window_ms: 60_000, capacity: 2_400 }),
            (ORDERS.to_string(), Limit { window_ms: 10_000, capacity: 300 }),
            (WS.to_string(), Limit { window_ms: 60_000, capacity: 2_400 }),
        ]);
        let configured = std::collections::BTreeMap::from([
            ("place".to_string(), costs(&[(ORDERS, 1)])),
            ("amend".to_string(), costs(&[(ORDERS, 1)])),
            ("reduce".to_string(), costs(&[(ORDERS, 1)])),
            ("ws_cancel".to_string(), costs(&[(WS, 1)])),
            ("cancel".to_string(), costs(&[(REST, 1), (WS, 1)])),
            ("deadman".to_string(), costs(&[(REST, 10)])),
            ("public_read".to_string(), costs(&[(REST, 20)])),
            ("listen_key".to_string(), costs(&[(REST, 1)])),
            ("ws_command_handshake".to_string(), costs(&[(WS, 5)])),
            ("ws_command_logon".to_string(), costs(&[(WS, 2)])),
            ("ws_order_status".to_string(), costs(&[(WS, 1)])),
        ]);
        let requests = ManagedRequests::new(1, limits.clone(), configured.clone(), 64, 8)?;
        crate::binance_request_load::validate_capability_costs(&requests)?;
        for (command, kind) in [(&economic, "ws_cancel"), (&protective, "cancel"), (&reduce, "reduce")] {
            let intent = state.commands.get(&command.id).ok_or("command not durable")?;
            assert_eq!(intent.cost_kind().0, kind);
        }
        assert_eq!(configured["place"], costs(&[(ORDERS, 1)]));
        assert_eq!(configured["ws_cancel"], costs(&[(WS, 1)]));
        // Counterexamples: any one cost lowered by one (to nothing where it
        // was one) is refused, by the budget's own construction or by the
        // floors.
        for (kind, entries) in &configured {
            for (dimension, cost) in entries {
                let mut lowered = configured.clone();
                let target = lowered.get_mut(kind).ok_or("kind missing")?;
                if *cost == 1 {
                    target.remove(dimension);
                } else {
                    target.insert(dimension.clone(), cost - 1);
                }
                let refused = ManagedRequests::new(1, limits.clone(), lowered, 64, 8)
                    .and_then(|requests| crate::binance_request_load::validate_capability_costs(&requests));
                assert!(refused.is_err(), "{kind}/{dimension} lowered to {} was accepted", cost - 1);
            }
        }
        Ok(())
    }

    /// The identity check of an unknown ordinary command
    /// (`command_link::identity_receipt`, what `Driver::verify_identities`
    /// books from an `order.status` answer): a Post whose order the venue
    /// reports is booked; an amendment whose order the venue still reports
    /// unchanged (the old price) is not inferred and stays for
    /// reconciliation; a command no longer unknown is skipped, so nothing is
    /// booked twice.
    #[test]
    fn identity_checks_book_matches_only_and_once() -> RigResult {
        use crate::command_link::identity_receipt;
        use mm_core::engine::CommandStatus;
        let (mut rig, _, now) = quoting_rig("protocol-identity")?;
        let (_, posts) = decide_and_attempt(&mut rig, now)?;
        let &(post_id, order_id, _, price, lots) = posts.iter().find(|post| post.2 == "BUY").ok_or("no buy Post")?;
        let binding = rig.binding().clone();
        let mut state: State = rig.engine.state().clone();
        let query_ns = state.clock_ns + 1;
        let post = state.commands.get(&post_id).ok_or("Post not durable")?.clone();
        let parameters = command_parameters(&binding, &state, &post.command)?;
        let client_id = binding.client_id(order_id)?;
        let reported = rest_answer(200, order(&parameters, &client_id, MARKET_MS + 60));
        // The Post unknown, the venue reports its order: booked.
        state.commands.get_mut(&post_id).ok_or("Post missing")?.status = CommandStatus::Unknown;
        let booked = identity_receipt(&binding, &state, post_id, &reported, query_ns).ok_or("a matching order is booked")?;
        assert_eq!(format!("{:?}", booked.outcome), "Accepted");
        // Resolved already (the receipt came by another path): skipped.
        state.commands.get_mut(&post_id).ok_or("Post missing")?.status = CommandStatus::Confirmed;
        assert!(identity_receipt(&binding, &state, post_id, &reported, query_ns).is_none());
        // An amendment of the order, one tick lower, unknown; the venue still
        // reports the order at the old price: its effect is not shown, so
        // nothing is inferred and reconciliation decides.
        let Action::Post { key, .. } = post.command.action else { return Err("not a Post".into()) };
        let id = state.commands.keys().next_back().copied().unwrap_or(0) + 1;
        let mut amend = post.clone();
        amend.command = Command {
            id, after_ack: Vec::new(),
            action: Action::Amend { key, new_generation: key.generation + 1, price: price - 1, total_lots: lots },
        };
        amend.status = CommandStatus::Unknown;
        state.commands.insert(id, amend);
        assert!(identity_receipt(&binding, &state, id, &reported, query_ns).is_none(), "an unchanged order is no amendment");
        // A refusal or no 200 answer books nothing either.
        assert!(identity_receipt(&binding, &state, id, &rest_answer(400, serde_json::json!({ "code": -2013, "msg": "x" })), query_ns).is_none());
        Ok(())
    }
}
