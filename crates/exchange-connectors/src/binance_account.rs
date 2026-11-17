//! Binance USD-M account snapshots for linear, single-market accounting.
//! Multi-collateral FX, hedge mode, external positions and inexact conversion
//! fail closed instead of inheriting unproven account-mode assumptions.
use crate::{Result, decimal, execution::Binding, hash};
use serde::{Deserialize, Serialize};
use serde_json::Value;
pub(crate) const SNAPSHOT_CHANGED: &str =
    "account and position snapshots disagree; re-read required";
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
fn wallet_money(v: &Value, scale: u8) -> Result<(i128, i128)> {
    let (atoms, residual) = mm_core::rounded_atoms(&money_text(v)?, scale)?;
    Ok((atoms, i128::from(residual != 0)))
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
fn entry_notional(binding: &Binding, position: i64, entry: &Value) -> Result<(i128, i128)> {
    if position == 0 {
        return Ok((0, 0));
    }
    let c = &binding.contract;
    let price = mm_core::nearest_atoms(&money_text(entry)?, 18)?;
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
        let wallet = wallet_money(&asset["walletBalance"], c.money_decimals)?;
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
    let (notional, notional_tolerance) = entry_notional(binding, position, &entry)?;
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
    if account["dualSidePosition"] != false {
        return Err("Binance hedge (dual-side) position mode unsupported".into());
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
    if row["marginType"] != "ISOLATED" {
        return Err("bound symbol must use isolated margin".into());
    }
    if row["isAutoAddMargin"] != false {
        return Err("auto-add margin must be explicitly disabled".into());
    }
    // The account-selected leverage sets the actual initial-margin fraction.
    // A conservative contract may reserve more than 1/leverage, but it must
    // never reserve less. Re-read this on every account-health grant so an
    // external leverage reduction cannot leave stale buying power usable.
    let leverage = row["leverage"]
        .as_u64()
        .filter(|value| *value > 0)
        .ok_or("missing or invalid symbol leverage")?;
    if binding
        .contract
        .initial_margin_numerator
        .checked_mul(i128::from(leverage))
        .ok_or("initial margin/leverage comparison overflow")?
        < binding.contract.initial_margin_denominator
    {
        return Err("contract initial margin understates account leverage requirement".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn actual_leverage_cannot_understate_the_reserved_initial_margin() {
        let config: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let binding: Binding = serde_json::from_value(config["binding"].clone()).unwrap();
        let mut account: Value =
            serde_json::from_str(include_str!("../tests/fixtures/binance/accountConfig.json"))
                .unwrap();
        account["dualSidePosition"] = Value::Bool(false);
        let account = serde_json::to_vec(&account).unwrap();
        let mut symbols: Value =
            serde_json::from_str(include_str!("../tests/fixtures/binance/symbolConfig.json"))
                .unwrap();
        symbols[0]["symbol"] = Value::String(binding.contract.identity.instrument.clone());
        symbols[0]["marginType"] = Value::String("ISOLATED".into());
        let checked =
            |rows: &Value| binance_mode(&binding, &account, &serde_json::to_vec(rows).unwrap());
        // Contract reserves 1/10. Equal and more conservative reserves pass;
        // an external change to 9x needs more margin and invalidates the grant.
        symbols[0]["leverage"] = Value::from(10);
        assert!(checked(&symbols).is_ok());
        symbols[0]["leverage"] = Value::from(21);
        assert!(checked(&symbols).is_ok());
        symbols[0]["leverage"] = Value::from(9);
        assert!(checked(&symbols).unwrap_err().contains("understates"));
        for invalid in [
            Value::Null,
            Value::from(0),
            Value::from(-1),
            Value::from(1.5),
        ] {
            symbols[0]["leverage"] = invalid;
            assert!(checked(&symbols).is_err());
        }
    }

    #[test]
    fn independent_account_snapshots_cannot_erase_or_duplicate_position() {
        let config: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let binding: Binding = serde_json::from_value(config["binding"].clone()).unwrap();
        let mut account: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/binance/account_v3_single_asset.json"
        ))
        .unwrap();
        let mut positions: Value = serde_json::from_str(include_str!(
            "../tests/fixtures/binance/positionRisk_v3_one_way.json"
        ))
        .unwrap();
        account["positions"][0]["symbol"] = Value::String("BTCUSDC".into());
        account["positions"][0]["positionAmt"] = Value::String("30".into());
        positions[0]["symbol"] = Value::String("BTCUSDC".into());
        positions[0]["marginAsset"] = Value::String("USDC".into());
        let read = |a: &Value, p: &Value| {
            decode(
                &binding,
                &serde_json::to_vec(a).unwrap(),
                &serde_json::to_vec(p).unwrap(),
            )
        };
        assert_eq!(read(&account, &positions).unwrap().position, 30_000);
        assert_eq!(
            read(&account, &serde_json::json!([])).unwrap_err(),
            SNAPSHOT_CHANGED
        );
        let mut different = positions.clone();
        different[0]["positionAmt"] = Value::String("29".into());
        assert_eq!(read(&account, &different).unwrap_err(), SNAPSHOT_CHANGED);
        let mut wrong_margin = positions.clone();
        wrong_margin[0]["marginAsset"] = Value::String("USDT".into());
        assert!(read(&account, &wrong_margin).is_err());
        let duplicate = account["positions"][0].clone();
        account["positions"].as_array_mut().unwrap().push(duplicate);
        assert!(
            read(&account, &positions)
                .unwrap_err()
                .contains("duplicate")
        );
    }
}
