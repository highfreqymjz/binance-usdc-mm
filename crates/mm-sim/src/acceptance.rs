//! Engineering correctness acceptance (chapter 14 §9 grade A).
//!
//! Checks simulated own-order and accounting invariants. These checks do
//! not certify the production decision entry or real-market profitability.
//!
//! Protocol, state machine, ledger, risk, recovery and replay invariants
//! checked under fault injection.

use crate::runner::PathOutcome;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Violation {
    pub strategy: String,
    pub market_seed: u64,
    pub invariant: &'static str,
}

/// Invariants: the strategy's delivered view never runs ahead of the true
/// fills, and after every in-flight private message it equals the ledger;
/// resolved and net wealth follow their identities; no trade means no fees.
pub fn check(outcomes: &[PathOutcome]) -> Vec<Violation> {
    let mut out = Vec::new();
    for o in outcomes {
        let mut fail = |invariant| {
            out.push(Violation {
                strategy: o.strategy.clone(),
                market_seed: o.market_seed,
                invariant,
            })
        };
        if o.reconciled_position != o.end_position {
            fail("reconciled position equals ledger position");
        }
        if o.reconciled_fill_lots != o.filled_lots {
            fail("reconciled fills equal true fills");
        }
        let w = &o.wealth;
        if w.resolved != w.end_cash + w.exit_delay_cash + w.exit_proceeds - w.exit_taker_fee {
            fail("resolved wealth identity");
        }
        if w.net != w.resolved - w.start - w.operating_cost {
            fail("net wealth identity");
        }
        if o.filled_lots == 0 && (w.fees != 0 || o.end_position != 0) {
            fail("no fills, no fees and no position");
        }
        if w.max_drawdown_closable < 0 || w.exit_taker_fee < 0 {
            fail("nonnegative costs");
        }
        let all_valued = o.unclosable_reviews == 0 && o.unclosable_fill_points == 0;
        if w.max_drawdown != all_valued.then_some(w.max_drawdown_closable) {
            fail("drawdown known exactly when every valuation point was closable");
        }
        let unclosable = o.unclosable_reviews + o.unclosable_fill_points;
        let bound_ok = match w.max_drawdown_bound {
            Some(b) => {
                b >= w.max_drawdown_closable
                    && (unclosable > 0 || Some(b) == w.max_drawdown)
                    && (o.extrapolated_points == unclosable)
            }
            None => unclosable > 0 && o.extrapolated_points < unclosable,
        };
        if !bound_ok {
            fail("drawdown bound covers the exact value and every point");
        }
        if w.peak < w.start || w.max_drawdown_closable < w.peak - w.resolved {
            fail("drawdown is measured from the running peak");
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        accounting::{ContractSpec, FeeRates},
        experiment::{ExperimentConfig, run_experiment},
        runner::AccountSpec,
        scenarios::matrix,
    };

    /// Every scenario's paths satisfy the invariants for every baseline.
    #[test]
    fn invariants_hold_across_the_matrix() {
        for scenario in matrix(10) {
            let out = run_experiment(&ExperimentConfig {
                scenario,
                account: AccountSpec {
                    contract: ContractSpec::usdc_linear(),
                    fees: FeeRates::binance_usdc_perpetual(4_000),
                    start_cash_atoms: 0,
                    operating_cost_atoms_per_second: 0,
                },
                paths: 2,
                seed: 3,
                alpha: 0.05,
                reference_calibration_paths: 2,
            })
            .unwrap();
            for o in &out.outcomes {
                assert_eq!(check(o), vec![], "{}", out.record.scenario_id);
            }
        }
    }
}
