//! Prediction-before-outcome scoring and real-account KPIs from the own-order
//! learning evidence (final design §9.2, §10.2, §10.3, §11, §15.5). Offline,
//! read-only: it reads `<state>/learning/*.ndjson` and never touches the
//! service, the WAL or the venue.
//!
//! - KPIs (§10.2): fills, `V_all = Σ|p·f|` over exchange-confirmed own fills
//!   (a round trip is not doubled; unfilled orders and Shadow candidates
//!   count nothing), fees, maker share, net trading wealth (self-financing
//!   cash plus inventory at the last official mark) and
//!   `e_all = 10^4 · net / V_all` (undefined at `V_all = 0`).
//! - Markouts (§10.3): per horizon, the mean of side·(mark − fill price)/price
//!   in bp — diagnostics only, never a second objective.
//! - Forward scoring (§15.5): each fill is attributed to the decision that
//!   prepared its order (frozen before the outcome); per decision the
//!   predicted value and advantage are set against the realized markouts of
//!   its fills, and decisions with no fill are reported as such (right
//!   censored: a cancel is the policy's choice, not a "never fills" label).
use crate::Result;
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path};

pub fn report(contract: &mm_core::contracts::Contract, dir: &Path) -> Result<Value> {
    let mut files: Vec<_> = std::fs::read_dir(dir)
        .map_err(|e| format!("{}: {e}", dir.display()))?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "ndjson"))
        .collect();
    files.sort();
    let mut records = Vec::new();
    for f in &files {
        for line in std::fs::read_to_string(f)
            .map_err(|e| e.to_string())?
            .lines()
        {
            if line.trim().is_empty() {
                continue;
            }
            records.push(serde_json::from_str::<Value>(line).map_err(|e| e.to_string())?);
        }
    }
    let money = 10_f64.powi(i32::from(contract.money_decimals));
    // Order -> the decision that prepared it (the last decision before the
    // command that created the order).
    let mut last_decision: Option<u64> = None;
    let mut decisions: BTreeMap<u64, Value> = BTreeMap::new();
    let mut order_decision: BTreeMap<u64, u64> = BTreeMap::new();
    let (mut fills, mut maker, mut v_all, mut fees) = (0u64, 0u64, 0.0_f64, 0.0_f64);
    let (mut cash, mut position, mut last_mark) = (0.0_f64, 0i128, None::<f64>);
    let mut markouts: BTreeMap<u64, (f64, u64)> = BTreeMap::new();
    let mut fill_markouts: BTreeMap<u64, Vec<f64>> = BTreeMap::new();
    let mut decision_fills: BTreeMap<u64, u64> = BTreeMap::new();
    for r in &records {
        let seq = r["seq"].as_u64().unwrap_or(0);
        match r["kind"].as_str() {
            Some("decision") => {
                last_decision = Some(seq);
                decisions.insert(
                    seq,
                    json!({
                        "value": r["proposal"]["decision"]["value"],
                        "advantage": r["proposal"]["decision"]["advantage"],
                        "choice": r["proposal"]["decision"]["choice"],
                        "artifact": r["proposal"]["artifact_hash"],
                    }),
                );
            }
            Some("command") => {
                let order = r["command"]["action"]
                    .as_object()
                    .and_then(|a| a.values().next())
                    .and_then(|v| v["key"]["id"].as_u64());
                if let (Some(order), Some(d)) = (order, last_decision) {
                    order_decision.entry(order).or_insert(d);
                }
            }
            Some("fill") => {
                let t = &r["trade"];
                let (side, qty, price) = (
                    t["side"].as_i64().unwrap_or(0),
                    t["quantity"].as_i64().unwrap_or(0),
                    t["price"].as_i64().unwrap_or(0),
                );
                let notional = contract.notional(price, qty)? as f64 / money;
                let fee = t["fee"].as_i64().map_or(0.0, |f| f as f64 / money);
                fills += 1;
                v_all += notional.abs();
                fees += fee;
                // GTX posts are makers; a reduce-only order may cross.
                if !r["order"]["reduce_only"].as_bool().unwrap_or(false) {
                    maker += 1;
                }
                cash += -(side as f64) * notional - fee;
                position += i128::from(side) * i128::from(qty);
                if let Some(order) = r["order_id"].as_u64()
                    && let Some(d) = order_decision.get(&order)
                {
                    *decision_fills.entry(*d).or_insert(0) += 1;
                }
            }
            Some("markout") => {
                let (h, mark, price, side) = (
                    r["horizon_s"].as_u64().unwrap_or(0),
                    r["mark_price_atoms"].as_f64().unwrap_or(0.0),
                    r["fill_price"].as_f64().unwrap_or(0.0),
                    r["side"].as_f64().unwrap_or(0.0),
                );
                if price > 0.0 {
                    let bp = side * (mark - price) / price * 1e4;
                    let e = markouts.entry(h).or_insert((0.0, 0));
                    e.0 += bp;
                    e.1 += 1;
                    if let Some(order) = r["order_id"].as_u64()
                        && let Some(d) = order_decision.get(&order)
                    {
                        fill_markouts.entry(*d).or_default().push(bp);
                    }
                }
                last_mark = Some(mark);
            }
            _ => {}
        }
    }
    let net = cash
        + last_mark.map_or(0.0, |m| {
            contract
                .notional(m as i64, i64::try_from(position).unwrap_or(0))
                .map_or(0.0, |n| n as f64 / money)
        });
    let scored: Vec<Value> = decisions
        .iter()
        .map(|(seq, d)| {
            let marks = fill_markouts.get(seq);
            json!({
                "seq": seq,
                "predicted": d,
                "fills": decision_fills.get(seq).copied().unwrap_or(0),
                "realized_markout_bp_mean": marks.map(|m| m.iter().sum::<f64>() / m.len() as f64),
                "censored": decision_fills.get(seq).is_none(),
            })
        })
        .collect();
    Ok(json!({
        "files": files.len(),
        "records": records.len(),
        "kpi": {
            "fills": fills,
            "maker_share": if fills > 0 { Some(maker as f64 / fills as f64) } else { None },
            "v_all": v_all,
            "fees": fees,
            "net_trading_wealth": net,
            "e_all_bp": if v_all > 0.0 { Some(1e4 * net / v_all) } else { None },
            "open_position_atoms": position.to_string(),
            "net_is_marked_at_last_official_mark": last_mark.is_some(),
        },
        "markout_bp_by_horizon_s": markouts
            .iter()
            .map(|(h, (sum, n))| (h.to_string(), json!({"mean": sum / *n as f64, "n": n})))
            .collect::<serde_json::Map<String, Value>>(),
        "decisions": scored,
        "caveat": "diagnostic KPIs and scores; not an objective, not a profit claim (no fills: nothing to claim)",
    }))
}
