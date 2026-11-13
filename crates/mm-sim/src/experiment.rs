//! A scenario experiment: every strategy on the same independent paths.
//!
//! Path `p` of scenario `s` draws its market and network randomness from
//! seeds derived from (seed, s, p); every strategy sees the same seeds, so
//! comparisons are paired. Next to the three baselines runs the reference
//! policy (the solved quoting model, calibrated on the scenario's own
//! fixed-spread paths with seeds of their own; see `reference`).

use crate::{
    economics::{
        DECOMPOSED_BOUNDS, PairedResult, StrategyResult, Verdict, decompose, drift_parts, paired,
    },
    evidence::{EvidenceRecord, sha256_hex},
    reference::{ReferenceMaker, calibrate, report},
    runner::{AccountSpec, PathOutcome, run_path, stream_seed},
    scenarios::{
        EXIT_DEPTH_QUANTILE, Scenario, calibrate_drift, calibrate_exit_depth, calibrate_loss_limit,
    },
    strategy::{Maker, NoTrade, Strategy},
};
use serde::{Deserialize, Serialize};
use trading_types::Result;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentConfig {
    pub scenario: Scenario,
    pub account: AccountSpec,
    pub paths: usize,
    pub seed: u64,
    /// One-sided level of the lower bounds.
    pub alpha: f64,
    /// Fixed-spread paths that calibrate the reference model; as many
    /// no-trade paths calibrate the exit depth extrapolation.
    pub reference_calibration_paths: u64,
}

/// The simulated baselines, freshly constructed per path.
pub fn baselines() -> Vec<Box<dyn Strategy>> {
    let q = crate::scenarios::BASELINE_MAX_LOTS;
    vec![
        Box::new(NoTrade),
        Box::new(Maker::fixed_spread(1, q)),
        Box::new(Maker::inventory_sensitive(1, q, 0.5)),
    ]
}

/// Paths per scenario when the runner is not told otherwise. At the
/// runner's per-bound Bonferroni level 0.05 / 187 the skewness-corrected
/// bound's false-rejection rate under skewness -2 is 3.41 +- 0.02 times
/// nominal at 40 paths, 1.68 +- 0.01 at 100 and 1.28 +- 0.01 at 200 (see
/// `stats`), so fewer paths than this overstate what the table shows.
pub const DEFAULT_PATHS: usize = 200;

/// Paired comparisons each experiment reports (see `run_experiment`): the
/// three among the baselines and the reference policy against each maker.
pub const PAIRED_COMPARISONS: usize = 5;

/// Bounds one experiment reports: one per baseline and for the reference
/// policy, the paired ones, and the reference policy's net after the
/// calibrated drift, alone and against the fixed spread.
pub fn tests_per_experiment() -> usize {
    baselines().len() + 1 + PAIRED_COMPARISONS + DECOMPOSED_BOUNDS
}

/// Per-bound level that keeps the family-wise error of every bound over
/// `experiments` experiments at most `family_alpha` (Bonferroni): reading
/// 17 scenarios x 11 bounds each at 5% would show about nine spurious
/// rejections when nothing works.
pub fn per_test_alpha(family_alpha: f64, experiments: usize) -> Result<f64> {
    if !(family_alpha > 0.0 && family_alpha < 0.5) || experiments == 0 {
        return Err("family alpha must be in (0, 0.5) over at least one experiment".into());
    }
    Ok(family_alpha / (experiments * tests_per_experiment()) as f64)
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExperimentOutput {
    pub outcomes: Vec<Vec<PathOutcome>>,
    pub record: EvidenceRecord,
}

pub fn run_experiment(config: &ExperimentConfig) -> Result<ExperimentOutput> {
    if config.paths == 0 {
        return Err("an experiment needs at least one path".into());
    }
    let exit_depth = calibrate_exit_depth(
        &config.scenario,
        &config.account,
        config.seed,
        config.reference_calibration_paths,
        EXIT_DEPTH_QUANTILE,
    )?;
    let path_spec = crate::runner::PathSpec {
        exit_depth: Some(exit_depth.extrapolation),
        ..config.scenario.path.clone()
    };
    let spec = &path_spec;
    let (calibration, solution) = calibrate(
        &config.scenario,
        &config.account,
        config.seed,
        config.reference_calibration_paths,
    )?;
    let count = baselines().len() + 1;
    let mut outcomes: Vec<Vec<PathOutcome>> = vec![Vec::new(); count];
    for p in 0..config.paths as u64 {
        let market = stream_seed(config.seed, &config.scenario.id, p, "market");
        let network = stream_seed(config.seed, &config.scenario.id, p, "network");
        let mut strategies = baselines();
        strategies.push(Box::new(ReferenceMaker::new(
            solution.clone(),
            spec.warmup_ns,
            spec.review_interval_ns,
        )));
        for (i, mut strategy) in strategies.into_iter().enumerate() {
            outcomes[i].push(run_path(
                spec,
                &config.account,
                strategy.as_mut(),
                market,
                network,
            )?);
        }
    }
    let drift = calibrate_drift(&config.scenario, &config.account, config.seed, config.paths)?;
    let tick_lot = config.account.contract.notional(1, 1)? as f64;
    let mut results: Vec<StrategyResult> = outcomes
        .iter()
        .map(|o| StrategyResult::from_paths(o, config.alpha))
        .collect::<Result<_>>()?;
    for (r, o) in results.iter_mut().zip(&outcomes) {
        let parts = drift_parts(o, &drift, tick_lot)?;
        r.mean_drift = Some(parts.iter().sum::<f64>() / parts.len() as f64);
    }
    let pairs: Vec<PairedResult> = vec![
        paired(&results[1], &results[0], config.alpha)?,
        paired(&results[2], &results[0], config.alpha)?,
        paired(&results[2], &results[1], config.alpha)?,
        paired(&results[3], &results[1], config.alpha)?,
        paired(&results[3], &results[2], config.alpha)?,
    ];
    debug_assert_eq!(pairs.len(), PAIRED_COMPARISONS);
    let reference_decomposition =
        decompose(&outcomes[3], &outcomes[1], &drift, tick_lot, config.alpha)?;
    let loss_limit = calibrate_loss_limit(&config.scenario, &config.account, config.seed)?;
    let verdict = Verdict::new(&results, loss_limit.as_ref().map(|l| l.limit_atoms));
    let simulated: Vec<(String, f64)> = results
        .iter()
        .map(|r| (r.strategy.clone(), r.summary.mean))
        .collect();
    let reference = report(
        &calibration,
        &solution,
        &config.account,
        spec.duration_ns,
        &simulated,
    )?;
    let bytes = serde_json::to_vec(config).map_err(|e| e.to_string())?;
    Ok(ExperimentOutput {
        outcomes,
        record: EvidenceRecord {
            scenario_id: config.scenario.id.clone(),
            config_sha256: sha256_hex(&bytes),
            seed: config.seed,
            paths: config.paths,
            results,
            paired: pairs,
            loss_limit,
            exit_depth,
            reference: Some(reference),
            drift,
            reference_decomposition,
            verdict,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        accounting::{ContractSpec, FeeRates},
        scenarios::matrix,
        stats::{Conclusion, lower_bound, paired_lower_bound},
    };

    fn config(paths: usize) -> ExperimentConfig {
        ExperimentConfig {
            scenario: matrix(15).remove(0),
            account: AccountSpec {
                contract: ContractSpec::usdc_linear(),
                fees: FeeRates::binance_usdc_perpetual(4_000),
                start_cash_atoms: 0,
                operating_cost_atoms_per_second: 100,
            },
            paths,
            seed: 9,
            alpha: 0.05,
            reference_calibration_paths: 6,
        }
    }

    #[test]
    fn baselines_are_simulated_and_errors_are_real() {
        let out = run_experiment(&config(6)).unwrap();
        let r = &out.record.results;
        assert_eq!(r.len(), 4);
        // No trade loses exactly the operating cost on every path.
        assert!(r[0].nets.iter().all(|n| *n == -1_500));
        assert!(matches!(r[0].lower_bound, Conclusion::Inconclusive { .. }));
        // Makers' path outcomes vary, so their standard errors are positive.
        for m in &r[1..] {
            assert!(m.mean_filled_lots > 0.0);
            assert!(m.summary.standard_error.unwrap() > 0.0);
            assert!(m.nets.windows(2).any(|w| w[0] != w[1]));
        }
        // Not a scaled copy of another result.
        assert_ne!(r[1].nets, r[2].nets);
        assert!(!out.record.verdict.production_policy_evaluated);
    }

    /// The runner reads 6 bounds per scenario over the whole matrix; the
    /// per-bound level keeps their family-wise error at the stated level.
    #[test]
    fn family_wise_level_covers_every_reported_bound() {
        let out = run_experiment(&config(2)).unwrap();
        let per = out.record.results.len()
            + out.record.paired.len()
            + crate::economics::DECOMPOSED_BOUNDS;
        assert_eq!(per, tests_per_experiment());
        let m = matrix(15).len();
        let a = per_test_alpha(0.05, m).unwrap();
        assert!((a * (m * per) as f64 - 0.05).abs() < 1e-15);
        // 17 scenarios (14 plus 3 cancellation-law variants) x 11 bounds
        // (4 strategies, 5 paired comparisons, the reference policy's net
        // after the calibrated drift alone and against the fixed spread).
        assert!((a - 0.05 / 187.0).abs() < 1e-15, "{a}");
        assert!(per_test_alpha(0.05, 0).is_err());
        assert!(per_test_alpha(0.0, m).is_err());
    }

    /// Every result carries the closed-world counters of its own paths.
    #[test]
    fn results_report_closed_world_counters() {
        let out = run_experiment(&config(3)).unwrap();
        for (r, paths) in out.record.results.iter().zip(&out.outcomes) {
            let sum = |f: fn(&crate::venue::Diagnostics) -> i64| {
                paths.iter().map(|o| f(&o.diagnostics)).sum::<i64>()
            };
            assert_eq!(
                r.diagnostics.market_order_lots,
                sum(|d| d.market_order_lots)
            );
            assert_eq!(
                r.diagnostics.pruned_external_lots,
                sum(|d| d.pruned_external_lots)
            );
            assert_eq!(r.diagnostics.truncated_lots, sum(|d| d.truncated_lots));
            assert!(r.diagnostics.market_order_lots > 0);
        }
    }

    /// The reference solution is wired into the simulation: its model is
    /// calibrated on the scenario's own fixed-spread paths (seeds of their
    /// own), its optimal policy runs in the simulator as a strategy that
    /// sees only the review clock and the delivered position (less than
    /// the baselines see), and each baseline gets a model regret
    /// V*_0(0) - V^pi_0(0) >= 0, the model's predicted value next to its
    /// simulated mean, and a simulated paired comparison with the
    /// reference policy on the same seeds.
    #[test]
    fn the_reference_policy_is_simulated_and_compared() {
        let out = run_experiment(&config(4)).unwrap();
        let r = &out.record;
        assert_eq!(r.results.len(), 4);
        let reference = &r.results[3];
        assert_eq!(reference.strategy, "reference");
        assert!(reference.mean_filled_lots > 0.0);
        let rep = r.reference.as_ref().unwrap();
        assert!(rep.calibration.bid_steps > 0 && rep.calibration.ask_steps > 0);
        let m = &rep.calibration.model;
        assert!(m.p_sell > 0.0 && m.p_sell < 1.0, "{m:?}");
        assert!(m.taker_fee > 0.0);
        assert_eq!(rep.baselines.len(), 3);
        for b in &rep.baselines {
            assert!(b.model_regret_atoms >= -1e-9, "{b:?}");
            let sim = r.results.iter().find(|x| x.strategy == b.strategy).unwrap();
            assert_eq!(b.simulated_mean_atoms, sim.summary.mean);
            assert!(
                (b.model_error_atoms - (b.model_value_atoms - b.simulated_mean_atoms)).abs() < 1e-9
            );
        }
        // No trade's model value is staying flat less the operating cost,
        // exactly its simulated outcome.
        assert_eq!(rep.baselines[0].model_value_atoms, -1_500.0);
        assert_eq!(rep.baselines[0].model_error_atoms, 0.0);
        let names: Vec<(&str, &str)> = r
            .paired
            .iter()
            .map(|p| (p.better.as_str(), p.baseline.as_str()))
            .collect();
        assert!(names.contains(&("reference", "fixed spread")));
        assert!(names.contains(&("reference", "inventory sensitive")));
        assert_eq!(
            r.results.len() + r.paired.len() + crate::economics::DECOMPOSED_BOUNDS,
            tests_per_experiment()
        );
    }

    /// Every strategy's drawdown has a conservative bound on every path,
    /// from the exit depth calibrated on the scenario's own no-trade paths:
    /// at least the lower bound over closable points, and the exact value
    /// when no path had an unclosable point.
    #[test]
    fn every_drawdown_is_bounded() {
        let mut c = config(4);
        c.scenario = matrix(15)
            .into_iter()
            .find(|s| s.id == "adversarial_trend")
            .unwrap();
        let out = run_experiment(&c).unwrap();
        let x = out.record.exit_depth.extrapolation;
        assert_eq!(x.window, c.scenario.path.venue.window);
        assert!(x.lots >= 1);
        assert_eq!(out.record.exit_depth.quantile, EXIT_DEPTH_QUANTILE);
        let mut extrapolated = 0;
        for (r, paths) in out.record.results.iter().zip(&out.outcomes) {
            let b = r.max_drawdown_bound.unwrap();
            assert!(b >= r.max_drawdown_closable, "{}", r.strategy);
            if r.unknown_drawdown_paths == 0 {
                assert_eq!(r.max_drawdown, Some(b));
            }
            for o in paths {
                assert!(o.wealth.max_drawdown_bound.is_some());
                extrapolated += o.extrapolated_points;
            }
        }
        assert!(extrapolated > 0, "no unclosable point to bound");
    }

    /// The reference policy's net is split per path into quoting,
    /// directional and the rest, which add up to the net; the directional
    /// part is split again into the calibrated drift's share (the path's
    /// own no-trade drift calibration path's rate times `int Q dt`) and the
    /// rest. Neither the quoting part (positive by construction for
    /// passive fills) nor the directional part (it holds the adverse moves
    /// after fills) is tested; the two bounds are the net after the drift
    /// and its paired lead over the fixed spread after each one's drift.
    #[test]
    fn the_reference_net_is_split_and_each_part_tested() {
        let c = config(4);
        let out = run_experiment(&c).unwrap();
        let d = &out.record.reference_decomposition;
        assert_eq!(d.strategy, "reference");
        let rates = &out.record.drift.rates_ticks_per_second;
        assert_eq!(rates.len(), c.paths);
        let tick_lot = c.account.contract.notional(1, 1).unwrap() as f64;
        let reference = &out.outcomes[3];
        let fixed = &out.outcomes[1];
        let (mut other, mut after, mut lead) = (0.0, Vec::new(), Vec::new());
        for (i, o) in reference.iter().enumerate() {
            let p = &o.decomposition;
            assert_eq!(d.quoting[i], p.quoting_atoms());
            assert_eq!(d.directional[i], p.directional_atoms());
            let drift = |x: &PathOutcome| {
                rates[i] * x.decomposition.inventory_lot_ns as f64 / 1e9 * tick_lot
            };
            assert!((d.drift[i] - drift(o)).abs() < 1e-6);
            assert!(
                (p.quoting_atoms() + p.directional_atoms() + p.other_atoms() - o.wealth.net as f64)
                    .abs()
                    < 1e-6
            );
            other += p.other_atoms();
            after.push(o.wealth.net as f64 - drift(o));
            lead.push(fixed[i].wealth.net as f64 - drift(&fixed[i]));
        }
        assert!((d.other_mean - other / 4.0).abs() < 1e-9);
        assert_eq!(d.after_drift, after);
        assert_eq!(d.after_drift_bound, lower_bound(&after, c.alpha).unwrap());
        assert_eq!(
            d.after_drift_lead_bound,
            paired_lower_bound(&after, &lead, c.alpha).unwrap()
        );
        assert_eq!(d.lead_baseline, "fixed spread");
        let r = &out.record.results[3];
        assert!((r.mean_quoting - d.quoting_summary.mean).abs() < 1e-9);
        assert!((r.mean_directional - d.directional_summary.mean).abs() < 1e-9);
        assert!((r.mean_drift.unwrap() - d.drift_summary.mean).abs() < 1e-9);
        assert!(
            (d.residual_summary.mean - (d.directional_summary.mean - d.drift_summary.mean)).abs()
                < 1e-6
        );
    }

    fn t_of(s: &crate::stats::Summary) -> f64 {
        s.mean / s.standard_error.unwrap()
    }

    /// Without a trend the calibrated drift's share is no different from
    /// zero, although the directional part is clearly negative there: the
    /// adverse moves right after fills land in it, so the directional part
    /// is not a trend gain and its sign says nothing about a trend.
    #[test]
    fn without_a_trend_the_drift_share_is_zero_but_the_directional_part_is_not() {
        for id in ["normal", "adversarial"] {
            let mut c = config(20);
            c.scenario = matrix(30).into_iter().find(|s| s.id == id).unwrap();
            let out = run_experiment(&c).unwrap();
            let d = &out.record.reference_decomposition;
            let drift = &out.record.drift.summary;
            assert!(t_of(drift).abs() < 3.0, "{id}: {drift:?}");
            assert!(t_of(&d.drift_summary).abs() < 3.0, "{id}: {d:?}");
            assert!(t_of(&d.directional_summary) < -3.0, "{id}: {d:?}");
            assert!(t_of(&d.residual_summary) < -3.0, "{id}: {d:?}");
        }
    }

    /// In a rally the calibrated fill chances are asymmetric, and the
    /// reference policy's net comes from the calibrated drift, not from
    /// quoting: the split shows it.
    #[test]
    fn a_rally_is_flagged_and_its_reference_profit_is_the_drift() {
        let mut c = config(10);
        c.scenario = matrix(30).into_iter().find(|s| s.id == "rally").unwrap();
        let out = run_experiment(&c).unwrap();
        let rf = out.record.reference.as_ref().unwrap();
        assert!(rf.calibration.implied_drift.asymmetric);
        assert!(t_of(&out.record.drift.summary) > 3.0);
        let d = &out.record.reference_decomposition;
        assert!(t_of(&d.drift_summary) > 3.0, "{d:?}");
        assert!(
            d.drift_summary.mean > 0.5 * d.directional_summary.mean,
            "{d:?}"
        );
        assert!(
            d.drift_summary.mean > 3.0 * d.quoting_summary.mean.abs(),
            "{d:?}"
        );
    }

    #[test]
    fn one_path_never_establishes_anything() {
        let out = run_experiment(&config(1)).unwrap();
        for r in &out.record.results {
            assert!(matches!(r.lower_bound, Conclusion::Inconclusive { .. }));
        }
        for p in &out.record.paired {
            assert!(!p.conclusion.rejects_nonpositive());
        }
    }

    #[test]
    fn experiments_repeat_exactly() {
        let a = run_experiment(&config(2)).unwrap();
        let b = run_experiment(&config(2)).unwrap();
        assert_eq!(a, b);
    }
}
