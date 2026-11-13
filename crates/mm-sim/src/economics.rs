//! Economic summaries of simulated paths, and what they do and do not show.
//!
<<<<<<< HEAD
//! Not evidence: see the crate documentation (no own orders, fabricated
//! baselines). Nothing here may be cited as acceptance.
//!
//! Layer 1: simulated resolved wealth per physical path.
//! Layer 2: comparison against baselines (No Trade, Simple Maker, Inventory-sensitive).
//! Layer 3: real-market calibration (joint law vs simulated joint law).
//! Layer 4: real order experiment design (shadow + authorized live).
//! Layer 5: statistical test of net incremental wealth > 0.
=======
//! Per strategy: the mean net wealth change over independent paths with its
//! real standard error and a one-sided t lower bound; the worst path and the
//! largest drawdown. Between strategies: paired differences on the same
//! seeds (common random numbers) with their own t bound.
//!
//! These numbers are evidence about the simulated worlds only: that the
//! model's machinery is internally consistent (G1) and where simple rules
//! fail when the model is wrong (G3). They are not evidence of real profit,
//! and no result here evaluates the production policy (see `strategy`).
>>>>>>> agent/91-sim-rounding

use crate::{
    runner::PathOutcome,
    scenarios::DriftCalibration,
    stats::{Conclusion, Summary, lower_bound, paired_lower_bound, summarize},
    venue::Diagnostics,
};
use serde::{Deserialize, Serialize};
use trading_types::Result;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StrategyResult {
    pub strategy: String,
    /// Net wealth change per path, money atoms.
    pub nets: Vec<i128>,
    pub summary: Summary,
    pub lower_bound: Conclusion,
    pub worst_net: i128,
    /// Largest path peak-to-trough drawdown; None when any path's drawdown is unknown
    /// (see `runner::Wealth::max_drawdown`).
    pub max_drawdown: Option<i128>,
    /// Largest path peak-to-trough drawdown over the valued points: a
    /// lower bound.
    pub max_drawdown_closable: i128,
    /// Paths whose drawdown is unknown.
    pub unknown_drawdown_paths: usize,
    /// Largest path drawdown bound (see `runner::Wealth::max_drawdown_bound`):
    /// a conservative upper bound, equal to `max_drawdown` when that is
    /// known; None when some path has no bound.
    pub max_drawdown_bound: Option<i128>,
    pub mean_filled_lots: f64,
    /// Means of the quoting and directional parts of the net (see
    /// `runner::PnlDecomposition`), money atoms; not tested here.
    pub mean_quoting: f64,
    pub mean_directional: f64,
    /// Mean of the calibrated drift's share of the directional part (see
    /// `drift_parts`); None until the experiment pairs the paths with a
    /// drift calibration.
    pub mean_drift: Option<f64>,
    pub mean_fees: f64,
    pub mean_funding: f64,
    /// Closed-world counters summed over the paths (see
    /// `venue::Diagnostics`), reported with every result.
    pub diagnostics: Diagnostics,
}

impl StrategyResult {
    pub fn from_paths(outcomes: &[PathOutcome], alpha: f64) -> Result<Self> {
        let first = outcomes.first().ok_or("no paths")?;
        if outcomes.iter().any(|o| o.strategy != first.strategy) {
            return Err("paths of different strategies".into());
        }
        let nets: Vec<i128> = outcomes.iter().map(|o| o.wealth.net).collect();
        let values: Vec<f64> = nets.iter().map(|v| *v as f64).collect();
        let n = outcomes.len() as f64;
        Ok(Self {
            strategy: first.strategy.clone(),
            summary: summarize(&values)?,
            lower_bound: lower_bound(&values, alpha)?,
            worst_net: *nets.iter().min().ok_or("no paths")?,
            max_drawdown: outcomes
                .iter()
                .map(|o| o.wealth.max_drawdown)
                .collect::<Option<Vec<i128>>>()
                .map(|v| v.into_iter().max().unwrap_or(0)),
            max_drawdown_closable: outcomes
                .iter()
                .map(|o| o.wealth.max_drawdown_closable)
                .max()
                .unwrap_or(0),
            unknown_drawdown_paths: outcomes
                .iter()
                .filter(|o| o.wealth.max_drawdown.is_none())
                .count(),
            max_drawdown_bound: outcomes
                .iter()
                .map(|o| o.wealth.max_drawdown_bound)
                .collect::<Option<Vec<i128>>>()
                .map(|v| v.into_iter().max().unwrap_or(0)),
            mean_filled_lots: outcomes.iter().map(|o| o.filled_lots as f64).sum::<f64>() / n,
            mean_quoting: outcomes
                .iter()
                .map(|o| o.decomposition.quoting_atoms())
                .sum::<f64>()
                / n,
            mean_directional: outcomes
                .iter()
                .map(|o| o.decomposition.directional_atoms())
                .sum::<f64>()
                / n,
            mean_drift: None,
            mean_fees: outcomes.iter().map(|o| o.wealth.fees as f64).sum::<f64>() / n,
            mean_funding: outcomes
                .iter()
                .map(|o| o.wealth.funding as f64)
                .sum::<f64>()
                / n,
            diagnostics: outcomes.iter().fold(Diagnostics::default(), |mut d, o| {
                d.add(&o.diagnostics);
                d
            }),
            nets,
        })
    }
}

/// Per path, the calibrated drift's share of the directional part, money
/// atoms: path `p`'s no-trade drift calibration rate (ticks per second, on
/// seeds of its own, so independent of path `p`) times its `int Q dt`
/// times the value of a tick on a lot. Its mean estimates `mu E[int Q dt]`
/// for the mid's drift `mu` without a separate estimate of `mu`: each
/// value carries the rate's own noise, so its standard error and every
/// bound built on it include the uncertainty of the calibrated drift.
pub fn drift_parts(
    outcomes: &[PathOutcome],
    drift: &DriftCalibration,
    tick_lot_atoms: f64,
) -> Result<Vec<f64>> {
    if drift.rates_ticks_per_second.len() != outcomes.len() {
        return Err("drift calibration needs one path per experiment path".into());
    }
    Ok(outcomes
        .iter()
        .zip(&drift.rates_ticks_per_second)
        .map(|(o, r)| {
            r * o.decomposition.inventory_lot_ns as f64 / crate::NANOS_PER_SECOND as f64
                * tick_lot_atoms
        })
        .collect())
}

/// The reference policy's mean net split over its paths (see
/// `runner::PnlDecomposition`):
///
/// - quoting: the gross spread against the external mid before each fill.
///   A passive fill buys below and sells above that mid, so this part is
///   positive by construction; it is no measure of profit and is not
///   tested.
/// - directional: inventory marked to the mid. It holds both a trend's
///   gain and the adverse moves after fills (negative in every scenario
///   without a trend), so it is not tested either; it is split into the
///   calibrated drift's share (`drift_parts`) and the rest.
/// - the rest: maker fees, funding, exit and operating cost.
///
/// Two bounds: the net after the calibrated drift (what the policy earns
/// beyond holding a trend it was told about), and its paired lead over
/// the fixed spread after each one's calibrated drift on the same paths.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecomposedResult {
    pub strategy: String,
    /// Per path, money atoms.
    pub quoting: Vec<f64>,
    pub directional: Vec<f64>,
    pub drift: Vec<f64>,
    pub quoting_summary: Summary,
    pub directional_summary: Summary,
    pub drift_summary: Summary,
    /// Directional minus the drift's share: adverse moves after fills and
    /// noise.
    pub residual_summary: Summary,
    /// Net minus the drift's share, per path.
    pub after_drift: Vec<f64>,
    pub after_drift_summary: Summary,
    pub after_drift_bound: Conclusion,
    /// The baseline of the paired lead, and the lead's mean and bound.
    pub lead_baseline: String,
    pub after_drift_lead_mean: f64,
    pub after_drift_lead_bound: Conclusion,
    /// Mean of the rest: maker fees, funding, exit and operating cost.
    pub other_mean: f64,
}

/// Lower bounds each decomposition reports: the net after the drift and
/// the paired lead after the drift.
pub const DECOMPOSED_BOUNDS: usize = 2;

/// Split the reference policy's `outcomes` and bound its net after the
/// calibrated drift, alone and against `baseline` on the same paths.
pub fn decompose(
    outcomes: &[PathOutcome],
    baseline: &[PathOutcome],
    drift: &DriftCalibration,
    tick_lot_atoms: f64,
    alpha: f64,
) -> Result<DecomposedResult> {
    let first = outcomes.first().ok_or("no paths")?;
    let base = baseline.first().ok_or("no baseline paths")?;
    if outcomes.iter().any(|o| o.strategy != first.strategy)
        || baseline.iter().any(|o| o.strategy != base.strategy)
    {
        return Err("paths of different strategies".into());
    }
    if outcomes.len() != baseline.len()
        || outcomes
            .iter()
            .zip(baseline)
            .any(|(a, b)| (a.market_seed, a.network_seed) != (b.market_seed, b.network_seed))
    {
        return Err("the paired lead needs the same paths".into());
    }
    let quoting: Vec<f64> = outcomes
        .iter()
        .map(|o| o.decomposition.quoting_atoms())
        .collect();
    let directional: Vec<f64> = outcomes
        .iter()
        .map(|o| o.decomposition.directional_atoms())
        .collect();
    let drift_share = drift_parts(outcomes, drift, tick_lot_atoms)?;
    let residual: Vec<f64> = directional
        .iter()
        .zip(&drift_share)
        .map(|(d, m)| d - m)
        .collect();
    let after_drift: Vec<f64> = outcomes
        .iter()
        .zip(&drift_share)
        .map(|(o, m)| o.wealth.net as f64 - m)
        .collect();
    let base_after: Vec<f64> = baseline
        .iter()
        .zip(drift_parts(baseline, drift, tick_lot_atoms)?)
        .map(|(o, m)| o.wealth.net as f64 - m)
        .collect();
    let n = outcomes.len() as f64;
    let other_mean = outcomes
        .iter()
        .map(|o| o.decomposition.other_atoms())
        .sum::<f64>()
        / n;
    let after_drift_lead_mean = after_drift
        .iter()
        .zip(&base_after)
        .map(|(a, b)| a - b)
        .sum::<f64>()
        / n;
    Ok(DecomposedResult {
        strategy: first.strategy.clone(),
        quoting_summary: summarize(&quoting)?,
        directional_summary: summarize(&directional)?,
        drift_summary: summarize(&drift_share)?,
        residual_summary: summarize(&residual)?,
        after_drift_summary: summarize(&after_drift)?,
        after_drift_bound: lower_bound(&after_drift, alpha)?,
        lead_baseline: base.strategy.clone(),
        after_drift_lead_mean,
        after_drift_lead_bound: paired_lower_bound(&after_drift, &base_after, alpha)?,
        quoting,
        directional,
        drift: drift_share,
        after_drift,
        other_mean,
    })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairedResult {
    pub better: String,
    pub baseline: String,
    pub mean_difference: f64,
    /// Lower bound on E[J_better - J_baseline] from paired paths.
    pub conclusion: Conclusion,
}

pub fn paired(a: &StrategyResult, b: &StrategyResult, alpha: f64) -> Result<PairedResult> {
    if a.nets.len() != b.nets.len() {
        return Err("paired comparison needs the same paths".into());
    }
    let x: Vec<f64> = a.nets.iter().map(|v| *v as f64).collect();
    let y: Vec<f64> = b.nets.iter().map(|v| *v as f64).collect();
    let conclusion = paired_lower_bound(&x, &y, alpha)?;
    let mean_difference = x.iter().zip(&y).map(|(p, q)| p - q).sum::<f64>() / x.len() as f64;
    Ok(PairedResult {
        better: a.strategy.clone(),
        baseline: b.strategy.clone(),
        mean_difference,
        conclusion,
    })
}

/// What a scenario run supports.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Verdict {
    /// Always false today: the production decision entry is not wired.
    pub production_policy_evaluated: bool,
    /// Every path of every strategy stayed within the scenario's loss limit
    /// (None when the scenario sets none).
    pub within_loss_limit: Option<bool>,
    pub statement: String,
}

impl Verdict {
    pub fn new(results: &[StrategyResult], max_path_loss_atoms: Option<i128>) -> Self {
        let within_loss_limit =
            max_path_loss_atoms.map(|limit| results.iter().all(|r| -r.worst_net <= limit));
        Self {
            production_policy_evaluated: false,
            within_loss_limit,
            statement: "simulated baselines and the calibrated reference policy only; \
                        internal-consistency evidence about the \
                        simulated world, not evidence of real profit; the production policy \
                        was not evaluated; lower bounds are approximate for skewed P&L and \
                        not valid for rare large losses, which only the worst path and the \
                        loss limit bound"
                .into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result(worst_net: i128) -> StrategyResult {
        StrategyResult {
            strategy: "s".into(),
            nets: vec![worst_net],
            summary: summarize(&[worst_net as f64]).unwrap(),
            lower_bound: lower_bound(&[worst_net as f64], 0.05).unwrap(),
            worst_net,
            max_drawdown: Some(0),
            max_drawdown_closable: 0,
            unknown_drawdown_paths: 0,
            max_drawdown_bound: Some(0),
            mean_filled_lots: 0.0,
            mean_quoting: 0.0,
            mean_directional: 0.0,
            mean_drift: None,
            mean_fees: 0.0,
            mean_funding: 0.0,
            diagnostics: Diagnostics::default(),
        }
    }

    /// The verdict says what the lower bounds cannot show: rare large
    /// losses a short sample does not contain (see `stats`).
    #[test]
    fn verdict_states_that_bounds_miss_rare_large_losses() {
        let v = Verdict::new(&[result(0)], None);
        assert!(v.statement.contains("not valid for rare large losses"));
        assert!(v.statement.contains("worst path"));
    }

    /// The loss limit is checked against the worst path of every strategy.
    #[test]
    fn verdict_checks_the_loss_limit() {
        let ok = [result(-10), result(5)];
        assert_eq!(Verdict::new(&ok, Some(10)).within_loss_limit, Some(true));
        let bad = [result(-11), result(5)];
        assert_eq!(Verdict::new(&bad, Some(10)).within_loss_limit, Some(false));
        assert_eq!(Verdict::new(&ok, None).within_loss_limit, None);
    }
}
