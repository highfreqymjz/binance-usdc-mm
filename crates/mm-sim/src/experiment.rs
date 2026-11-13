//! A scenario experiment: every strategy on the same independent paths.
//!
//! Path `p` of scenario `s` draws its market and network randomness from
//! seeds derived from (seed, s, p); every strategy sees the same seeds, so
//! comparisons are paired.

use crate::{
    economics::{PairedResult, StrategyResult, Verdict, paired},
    evidence::{EvidenceRecord, sha256_hex},
    runner::{AccountSpec, PathOutcome, run_path, stream_seed},
    scenarios::{Scenario, calibrate_loss_limit},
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
/// runner's per-bound Bonferroni level the skewness-corrected bound's false
/// rejection rate under skewness -2 is about 3.0x nominal at 40 paths and
/// about 1.1x at 200 (see `stats`), so fewer paths than this overstate
/// what the table shows.
pub const DEFAULT_PATHS: usize = 200;

/// Paired comparisons each experiment reports (see `run_experiment`).
pub const PAIRED_COMPARISONS: usize = 3;

/// Bounds one experiment reports: one per baseline plus the paired ones.
pub fn tests_per_experiment() -> usize {
    baselines().len() + PAIRED_COMPARISONS
}

/// Per-bound level that keeps the family-wise error of every bound over
/// `experiments` experiments at most `family_alpha` (Bonferroni): reading
/// 17 scenarios x 6 bounds each at 5% would show about five spurious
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
    let count = baselines().len();
    let mut outcomes: Vec<Vec<PathOutcome>> = vec![Vec::new(); count];
    for p in 0..config.paths as u64 {
        let market = stream_seed(config.seed, &config.scenario.id, p, "market");
        let network = stream_seed(config.seed, &config.scenario.id, p, "network");
        for (i, mut strategy) in baselines().into_iter().enumerate() {
            outcomes[i].push(run_path(
                &config.scenario.path,
                &config.account,
                strategy.as_mut(),
                market,
                network,
            )?);
        }
    }
    let results: Vec<StrategyResult> = outcomes
        .iter()
        .map(|o| StrategyResult::from_paths(o, config.alpha))
        .collect::<Result<_>>()?;
    let pairs: Vec<PairedResult> = vec![
        paired(&results[1], &results[0], config.alpha)?,
        paired(&results[2], &results[0], config.alpha)?,
        paired(&results[2], &results[1], config.alpha)?,
    ];
    debug_assert_eq!(pairs.len(), PAIRED_COMPARISONS);
    let loss_limit = calibrate_loss_limit(&config.scenario, &config.account, config.seed)?;
    let verdict = Verdict::new(&results, loss_limit.as_ref().map(|l| l.limit_atoms));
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
        stats::Conclusion,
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
        }
    }

    #[test]
    fn baselines_are_simulated_and_errors_are_real() {
        let out = run_experiment(&config(6)).unwrap();
        let r = &out.record.results;
        assert_eq!(r.len(), 3);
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
        let per = out.record.results.len() + out.record.paired.len();
        assert_eq!(per, tests_per_experiment());
        let m = matrix(15).len();
        let a = per_test_alpha(0.05, m).unwrap();
        assert!((a * (m * per) as f64 - 0.05).abs() < 1e-15);
        // 17 scenarios (14 plus 3 cancellation-law variants) x 6 bounds.
        assert!((a - 0.05 / 102.0).abs() < 1e-15, "{a}");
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
