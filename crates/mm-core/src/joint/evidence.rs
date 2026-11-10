//! Evidence calculations consume reconciled economic ledger values. They never
//! manufacture missing fills/fees or sum overlapping per-order markouts as PnL.
use super::{
    decision::{Estimate, estimate},
    numeric::positive_mass,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use trading_types::Result;
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LotScenario {
    pub probability: f64,
    pub filled_lot_net_values: Vec<f64>,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarginalLots {
    pub expected_total_by_size: Vec<f64>,
    pub marginal_value: Vec<f64>,
    pub fill_probability: Vec<f64>,
    pub conditional_value: Vec<Option<f64>>,
}
/// Diagnostic §30.4 identity only. Reusing these values for a different amend,
/// exit or inventory policy requires new joint predictions for that action.
pub fn marginal_lots(scenarios: &[LotScenario], maximum_lots: usize) -> Result<MarginalLots> {
    if maximum_lots == 0
        || (positive_mass(&scenarios.iter().map(|s| s.probability).collect::<Vec<_>>())? - 1.0)
            .abs()
            > 1e-10
        || scenarios.iter().any(|s| {
            s.filled_lot_net_values.len() > maximum_lots
                || s.filled_lot_net_values.iter().any(|v| !v.is_finite())
        })
    {
        return Err("invalid nested marginal-lot joint scenarios".into());
    }
    let mut value = vec![0.0; maximum_lots];
    let mut probability = vec![0.0; maximum_lots];
    for s in scenarios {
        for (k, v) in s.filled_lot_net_values.iter().enumerate() {
            value[k] += s.probability * v;
            probability[k] += s.probability;
        }
    }
    let mut total = vec![0.0];
    for v in &value {
        total.push(total.last().copied().unwrap_or(0.0) + v);
    }
    let conditional = value
        .iter()
        .zip(&probability)
        .map(|(v, p)| if *p > 0.0 { Some(v / p) } else { None })
        .collect();
    Ok(MarginalLots {
        expected_total_by_size: total,
        marginal_value: value,
        fill_probability: probability,
        conditional_value: conditional,
    })
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Window {
    pub id: String,
    pub block: String,
    pub policy_version: String,
    pub source_sha256: String,
    pub start: f64,
    pub end: f64,
    /// These are ledger-provided TOTAL economic wealth, not summed order labels.
    pub start_mark_wealth: f64,
    pub end_mark_wealth: f64,
    pub start_close_wealth: f64,
    pub end_close_wealth: f64,
    pub external_net_inflow: f64,
    pub operating_cost: f64,
    /// Diagnostics already included in the ledger's wealth: do not subtract again.
    pub realized_fees: f64,
    pub realized_funding: f64,
    pub all_execution_notional: f64,
    pub capital_seconds: f64,
    pub absolute_inventory_seconds: f64,
    pub downtime_seconds: f64,
    pub decisions: u64,
    pub wait_decisions: u64,
    pub requests: u64,
    pub unresolved_orders: u64,
    pub unresolved_fees: u64,
    pub source_gaps: bool,
    pub maximum_path_loss: f64,
}
impl Window {
    pub fn validate(&self) -> Result<()> {
        if self.id.is_empty()
            || self.block.is_empty()
            || self.policy_version.is_empty()
            || self.source_sha256.len() != 64
            || !self.source_sha256.bytes().all(|b| b.is_ascii_hexdigit())
            || [
                self.start,
                self.end,
                self.start_mark_wealth,
                self.end_mark_wealth,
                self.start_close_wealth,
                self.end_close_wealth,
                self.external_net_inflow,
                self.operating_cost,
                self.realized_fees,
                self.realized_funding,
                self.all_execution_notional,
                self.capital_seconds,
                self.absolute_inventory_seconds,
                self.downtime_seconds,
                self.maximum_path_loss,
            ]
            .iter()
            .any(|x| !x.is_finite())
            || self.end <= self.start
            || self.operating_cost < 0.0
            || self.all_execution_notional < 0.0
            || self.capital_seconds < 0.0
            || self.absolute_inventory_seconds < 0.0
            || self.downtime_seconds < 0.0
            || self.downtime_seconds > self.end - self.start
            || self.maximum_path_loss < 0.0
            || self.wait_decisions > self.decisions
        {
            return Err("invalid account evaluation window".into());
        }
        Ok(())
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Report {
    pub policy_version: String,
    pub windows: usize,
    pub blocks: usize,
    pub elapsed: f64,
    pub net_mark_change: f64,
    pub net_executable_change: f64,
    pub usdc_per_second: f64,
    pub per_turnover_bps: Option<f64>,
    pub block_rate_estimate: Option<Estimate>,
    pub fees: f64,
    pub funding: f64,
    pub operating_cost: f64,
    pub total_notional: f64,
    pub capital_seconds: f64,
    pub inventory_seconds: f64,
    pub downtime_seconds: f64,
    pub decisions: u64,
    pub waits: u64,
    pub requests: u64,
    pub unresolved_orders: u64,
    pub unresolved_fees: u64,
    pub source_gap_windows: usize,
    pub maximum_path_loss: f64,
    pub final_wealth_is_provisional: bool,
}
pub fn report(windows: &[Window]) -> Result<Report> {
    let first = windows.first().ok_or("no account evaluation windows")?;
    let mut ids = BTreeSet::new();
    let mut blocks: BTreeMap<String, (f64, f64)> = BTreeMap::new();
    let mut result = Report {
        policy_version: first.policy_version.clone(),
        windows: windows.len(),
        blocks: 0,
        elapsed: 0.0,
        net_mark_change: 0.0,
        net_executable_change: 0.0,
        usdc_per_second: 0.0,
        per_turnover_bps: None,
        block_rate_estimate: None,
        fees: 0.0,
        funding: 0.0,
        operating_cost: 0.0,
        total_notional: 0.0,
        capital_seconds: 0.0,
        inventory_seconds: 0.0,
        downtime_seconds: 0.0,
        decisions: 0,
        waits: 0,
        requests: 0,
        unresolved_orders: 0,
        unresolved_fees: 0,
        source_gap_windows: 0,
        maximum_path_loss: 0.0,
        final_wealth_is_provisional: false,
    };
    for (i, w) in windows.iter().enumerate() {
        w.validate()?;
        if !ids.insert(&w.id) || w.policy_version != result.policy_version {
            return Err("duplicate/mixed-policy account windows".into());
        }
        if i > 0 {
            let previous = &windows[i - 1];
            if previous.end != w.start
                || previous.end_mark_wealth != w.start_mark_wealth
                || previous.end_close_wealth != w.start_close_wealth
            {
                return Err(
                    "account windows overlap, omit time or lose boundary inventory/orders".into(),
                );
            }
        }
        let dt = w.end - w.start;
        let mark =
            w.end_mark_wealth - w.start_mark_wealth - w.external_net_inflow - w.operating_cost;
        let close =
            w.end_close_wealth - w.start_close_wealth - w.external_net_inflow - w.operating_cost;
        let b = blocks.entry(w.block.clone()).or_default();
        b.0 += mark;
        b.1 += dt;
        result.elapsed += dt;
        result.net_mark_change += mark;
        result.net_executable_change += close;
        result.fees += w.realized_fees;
        result.funding += w.realized_funding;
        result.operating_cost += w.operating_cost;
        result.total_notional += w.all_execution_notional;
        result.capital_seconds += w.capital_seconds;
        result.inventory_seconds += w.absolute_inventory_seconds;
        result.downtime_seconds += w.downtime_seconds;
        result.decisions = result
            .decisions
            .checked_add(w.decisions)
            .ok_or("decision count overflow")?;
        result.waits = result
            .waits
            .checked_add(w.wait_decisions)
            .ok_or("wait count overflow")?;
        result.requests = result
            .requests
            .checked_add(w.requests)
            .ok_or("request count overflow")?;
        // Count unresolved evidence at the FINAL boundary; earlier unresolved
        // items remain in wealth and may have been reconciled in later windows.
        result.unresolved_orders = w.unresolved_orders;
        result.unresolved_fees = w.unresolved_fees;
        result.source_gap_windows += usize::from(w.source_gaps);
        result.maximum_path_loss = result.maximum_path_loss.max(w.maximum_path_loss);
    }
    result.blocks = blocks.len();
    result.usdc_per_second = result.net_mark_change / result.elapsed;
    if result.total_notional > 0.0 {
        result.per_turnover_bps = Some(result.net_mark_change / result.total_notional * 10000.0);
    }
    if blocks.len() >= 2 {
        let count = blocks.len() as f64;
        let sum = blocks
            .values()
            .map(|(pnl, seconds)| (pnl - result.usdc_per_second * seconds).powi(2))
            .sum::<f64>();
        result.block_rate_estimate = Some(Estimate {
            mean: result.usdc_per_second,
            standard_error: (count / (count - 1.0) * sum).sqrt() / result.elapsed,
            samples: blocks.len(),
        });
    }
    result.final_wealth_is_provisional =
        result.unresolved_orders > 0 || result.unresolved_fees > 0 || result.source_gap_windows > 0;
    Ok(result)
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillCalibrationRow {
    pub probabilities: BTreeMap<i64, f64>,
    pub realized_lots: i64,
    pub predicted_loss_quantile: f64,
    pub realized_loss: f64,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Calibration {
    pub rows: usize,
    pub multiclass_brier: f64,
    pub randomized_pit_ks: f64,
    pub tail_exceedance_rate: f64,
    pub unsupported_outcomes: usize,
}
pub fn calibrate(rows: &[FillCalibrationRow], seed: u64) -> Result<Calibration> {
    if rows.is_empty() {
        return Err("no calibration rows".into());
    }
    let mut rng = super::numeric::Random::new(seed);
    let mut brier = 0.0;
    let mut pits = Vec::new();
    let mut exceeds = 0;
    let mut unsupported = 0;
    for r in rows {
        if r.realized_lots < 0
            || r.probabilities.keys().any(|q| *q < 0)
            || (positive_mass(&r.probabilities.values().copied().collect::<Vec<_>>())? - 1.0).abs()
                > 1e-10
            || !r.predicted_loss_quantile.is_finite()
            || !r.realized_loss.is_finite()
        {
            return Err("invalid joint calibration row".into());
        }
        let atom = r
            .probabilities
            .get(&r.realized_lots)
            .copied()
            .unwrap_or(0.0);
        unsupported += usize::from(atom == 0.0);
        brier += r
            .probabilities
            .iter()
            .map(|(q, p)| (p - f64::from(*q == r.realized_lots)).powi(2))
            .sum::<f64>()
            + f64::from(!r.probabilities.contains_key(&r.realized_lots));
        let lower: f64 = r
            .probabilities
            .range(..r.realized_lots)
            .map(|(_, p)| p)
            .sum();
        pits.push(lower + rng.uniform() * atom);
        exceeds += usize::from(r.realized_loss > r.predicted_loss_quantile);
    }
    pits.sort_by(f64::total_cmp);
    let n = rows.len() as f64;
    let mut ks = 0.0_f64;
    for (i, p) in pits.iter().enumerate() {
        ks = ks
            .max(((i + 1) as f64 / n - p).abs())
            .max((p - i as f64 / n).abs());
    }
    Ok(Calibration {
        rows: rows.len(),
        multiclass_brier: brier / n,
        randomized_pit_ks: ks,
        tail_exceedance_rate: exceeds as f64 / n,
        unsupported_outcomes: unsupported,
    })
}
/// A predeclared fixed-window decision; repeated peeking needs a different
/// statistical contract. This multiplier is not a distribution-free guarantee.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Promotion {
    Promote,
    StopHypothesis,
    InsufficientEvidence,
}
pub fn promotion(
    block_differences: &[f64],
    minimum_economic_improvement: f64,
    se_multiple: f64,
) -> Result<Promotion> {
    if !minimum_economic_improvement.is_finite()
        || minimum_economic_improvement < 0.0
        || !se_multiple.is_finite()
        || se_multiple < 0.0
    {
        return Err("invalid fixed-window decision contract".into());
    }
    let e = estimate(block_differences)?;
    Ok(
        if e.mean - se_multiple * e.standard_error > minimum_economic_improvement {
            Promotion::Promote
        } else if e.mean + se_multiple * e.standard_error < minimum_economic_improvement {
            Promotion::StopHypothesis
        } else {
            Promotion::InsufficientEvidence
        },
    )
}
