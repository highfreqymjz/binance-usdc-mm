//! Offline scenario runner. Usage:
//! `mm-sim <taker-fee-millibp> <operating-cost-atoms-per-second> [paths] [seconds]`.
//! The maker fee is 0 (Binance USDC perpetual); the taker fee (1 bp = 1000)
//! and the operating cost (money atoms per second of session, 1 USDC = 1e6
//! atoms) are required inputs, since both enter J = W_resolved - W_start -
//! operating cost; both are printed with the results. Results describe the
//! simulated worlds only.
//!
//! Every lower bound printed (4 per scenario, 5 paired and the reference
//! policy's net after the calibrated drift, alone and against the fixed
//! spread, over the whole matrix) uses the
//! Bonferroni level `0.05 / (scenarios x 11)`. The
//! family-wise false-rejection rate is then at most 5% only for normal
//! P&L; for skewed P&L the skewness-corrected bound is approximate, and at
//! this tail level (0.05 / 187) its per-bound rate under skewness -2 is
//! 3.41 +- 0.02 times nominal at 40 paths, 1.68 at 100 and 1.28 at the
//! default 200 (+- 0.01; `stats`), so up to about 17%, 8.4% or 6.4%
//! family-wise. For rare large losses the bound is not valid at all
//! (see `stats`); the worst path and the loss limit speak to those.
use mm_sim::{
    accounting::{ContractSpec, FeeRates},
    experiment::{DEFAULT_PATHS, ExperimentConfig, per_test_alpha, run_experiment},
    runner::AccountSpec,
    scenarios::{CANCEL_LAW_PAIRS, matrix},
    stats::{Conclusion, Summary},
};

fn usdc(atoms: f64) -> f64 {
    atoms / 1e6
}

/// Mean over standard error, two-sided reading; n/a without a spread.
fn t_stat(s: &Summary) -> String {
    match s.standard_error {
        Some(e) if e > 0.0 => format!("{:.1}", s.mean / e),
        _ => "n/a".into(),
    }
}

fn run() -> Result<(), String> {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 3 || args.len() > 5 {
        return Err(
            "usage: mm-sim <taker-fee-millibp> <operating-cost-atoms-per-second> [paths] [seconds]"
                .into(),
        );
    }
    let taker: i64 = args[1].parse().map_err(|_| "invalid taker fee")?;
    let operating_cost: i128 = args[2]
        .parse()
        .ok()
        .filter(|c: &i128| *c >= 0)
        .ok_or("invalid operating cost: atoms per second, nonnegative")?;
    let paths: usize = args
        .get(3)
        .map_or(Ok(DEFAULT_PATHS), |a| a.parse())
        .map_err(|_| "invalid paths")?;
    let seconds: u64 = args
        .get(4)
        .map_or(Ok(60), |a| a.parse())
        .map_err(|_| "invalid seconds")?;
    let account = AccountSpec {
        contract: ContractSpec::usdc_linear(),
        fees: FeeRates::binance_usdc_perpetual(taker),
        start_cash_atoms: 0,
        operating_cost_atoms_per_second: operating_cost,
    };
    println!(
        "mm-sim: simulated worlds only; not evidence of real profit; production policy not evaluated; strategies: three baselines and the calibrated reference policy."
    );
    let scenarios = matrix(seconds);
    let family_alpha = 0.05;
    let alpha = per_test_alpha(family_alpha, scenarios.len())?;
    println!(
        "maker fee 0, taker fee {taker} millibp, operating cost {operating_cost} atoms/s, {paths} paths x {seconds} s per scenario, USDC per path"
    );
    println!(
        "lower bounds at one-sided level {alpha:.2e} each (Bonferroni, family-wise {family_alpha} exact for normal P&L only); skewness-corrected t"
    );
    println!(
        "  measured per-bound false-rejection rate at 0.05/187 under skewness -2: 3.41x nominal at 40 paths, 1.68x at 100, 1.28x at 200 (+-0.02; {paths} paths here){}",
        if paths < DEFAULT_PATHS {
            "; fewer paths than the default overstate the table"
        } else {
            ""
        }
    );
    println!(
        "  not valid for rare large losses absent from the sample (a positive bound says nothing about them): read the worst path, the loss limit and the stress scenarios"
    );
    let mut means: Vec<(String, Vec<(String, f64)>)> = Vec::new();
    for scenario in scenarios {
        let out = run_experiment(&ExperimentConfig {
            scenario,
            account: account.clone(),
            paths,
            seed: 42,
            alpha,
            reference_calibration_paths: 40,
        })?;
        let r = &out.record;
        means.push((
            r.scenario_id.clone(),
            r.results
                .iter()
                .map(|s| (s.strategy.clone(), s.summary.mean))
                .collect(),
        ));
        println!(
            "[{}] config {} path loss limit {} within: {}",
            r.scenario_id,
            &r.config_sha256[..12],
            r.loss_limit.as_ref().map_or("none".into(), |l| format!(
                "{:.4} ({} lots x ({} + {}) ticks, q{} of {} no-trade paths, + taker fee + operating cost)",
                usdc(l.limit_atoms as f64),
                l.lots,
                l.excursion_ticks,
                l.exit_ticks,
                l.quantile,
                l.paths
            )),
            r.verdict
                .within_loss_limit
                .map_or("not checked".into(), |w| w.to_string())
        );
        let x = &r.exit_depth;
        println!(
            "  exit depth beyond the window (drawdown upper bounds only): {} lots per {} ticks from one tick beyond the {}-tick window (q{} over {} no-trade paths of each path's thinnest side), taker fee rounded up",
            x.extrapolation.lots,
            x.extrapolation.per_ticks,
            x.extrapolation.window,
            x.quantile,
            x.paths
        );
        for s in &r.results {
            let lb = match &s.lower_bound {
                Conclusion::Bound { lower, .. } => format!("{:.4}", usdc(*lower)),
                Conclusion::Inconclusive { reason } => format!("n/a ({reason})"),
            };
            println!(
                "  {:<20} mean {:>9.4} se {:>8} skew {:>6} lower {} worst {:.4} fills {:.1}",
                s.strategy,
                usdc(s.summary.mean),
                s.summary
                    .standard_error
                    .map_or("n/a".into(), |e| format!("{:.4}", usdc(e))),
                s.summary
                    .skewness
                    .map_or("n/a".into(), |g| format!("{g:.2}")),
                lb,
                usdc(s.worst_net as f64),
                s.mean_filled_lots
            );
            println!(
                "  {:<20} mean quoting part {:.4} (positive by construction for passive fills) directional part {:.4} of which calibrated drift {}",
                "",
                usdc(s.mean_quoting),
                usdc(s.mean_directional),
                s.mean_drift
                    .map_or("n/a".into(), |d| format!("{:.4}", usdc(d)))
            );
            println!(
                "  {:<20} max peak-to-trough drawdown: exact {} (unclosable on {} paths); lower bound {:.4} (closable points only); upper bound {} (conservative, assumes the exit depth above)",
                "",
                s.max_drawdown
                    .map_or("unknown".into(), |d| format!("{:.4}", usdc(d as f64))),
                s.unknown_drawdown_paths,
                usdc(s.max_drawdown_closable as f64),
                s.max_drawdown_bound
                    .map_or("unknown".into(), |d| format!("{:.4}", usdc(d as f64))),
            );
            let d = &s.diagnostics;
            println!(
                "  {:<20} closed world: market lots {} pruned {} truncated {} backstop {} crossing adds {} unfilled {}",
                "",
                d.market_order_lots,
                d.pruned_external_lots,
                d.truncated_lots,
                d.backstop_lots,
                d.crossing_external_limits,
                d.unfilled_market_lots
            );
        }
        if let Some(rf) = &r.reference {
            let m = &rf.calibration.model;
            println!(
                "  reference model ({} fixed-spread paths): fill/step bid {:.3} ask {:.3}, adverse {:.3}, quiet move {:.3} x {:.2} ticks, half spread {:.2}, taker {:.1} ticks/lot; optimal value {:.4}",
                rf.calibration.paths,
                m.p_sell,
                m.p_buy,
                m.adverse,
                m.volatility,
                m.move_ticks,
                m.half_spread,
                m.taker_fee,
                usdc(rf.optimal_value_atoms)
            );
            for b in &rf.baselines {
                println!(
                    "  {:<20} model regret {:.4} model value {:.4} simulated {:.4} model error {:.4}",
                    b.strategy,
                    usdc(b.model_regret_atoms),
                    usdc(b.model_value_atoms),
                    usdc(b.simulated_mean_atoms),
                    usdc(b.model_error_atoms)
                );
            }
        }
        let drift = r
            .reference
            .as_ref()
            .is_some_and(|rf| rf.calibration.implied_drift.asymmetric);
        if let Some(rf) = &r.reference {
            let d = &rf.calibration.implied_drift;
            println!(
                "  implied drift: per-path fill/step ask - bid {:.4} (t {}, two-sided 5% critical {}), model drift {:.1} ticks per session{}",
                d.difference.mean,
                d.t.map_or("n/a".into(), |t| format!("{t:.1}")),
                d.critical.map_or("n/a".into(), |c| format!("{c:.2}")),
                d.model_drift_ticks,
                if d.asymmetric {
                    ": ASYMMETRIC FILLS - the reference policy trades a known drift; read its net after the calibrated drift below, not its net"
                } else {
                    ": not detected"
                }
            );
        }
        let dc = &r.drift;
        println!(
            "  mid drift on {} no-trade paths (seeds of their own, one per path): {:.4} ticks/s (se {}, t {})",
            dc.summary.n,
            dc.summary.mean,
            dc.summary
                .standard_error
                .map_or("n/a".into(), |e| format!("{e:.4}")),
            t_stat(&dc.summary)
        );
        let rd = &r.reference_decomposition;
        let part = |c: &Conclusion| match c {
            Conclusion::Bound {
                lower,
                reject_nonpositive,
                ..
            } => format!("lower {:.4} rejects<=0: {reject_nonpositive}", usdc(*lower)),
            Conclusion::Inconclusive { reason } => format!("n/a ({reason})"),
        };
        println!(
            "  reference P&L = quoting {:.4} (gross spread against the mid before each fill; positive by construction for passive fills, not a profit measure, not tested) + directional {:.4} (= calibrated drift {:.4}, t {}, + adverse moves after fills and noise {:.4}, t {}) + fees, funding, exit and operating cost {:.4}",
            usdc(rd.quoting_summary.mean),
            usdc(rd.directional_summary.mean),
            usdc(rd.drift_summary.mean),
            t_stat(&rd.drift_summary),
            usdc(rd.residual_summary.mean),
            t_stat(&rd.residual_summary),
            usdc(rd.other_mean)
        );
        println!(
            "  reference net after the calibrated drift: mean {:.4} {}",
            usdc(rd.after_drift_summary.mean),
            part(&rd.after_drift_bound)
        );
        println!(
            "  reference - {} after each one's calibrated drift: mean {:.4} {}",
            rd.lead_baseline,
            usdc(rd.after_drift_lead_mean),
            part(&rd.after_drift_lead_bound)
        );
        for p in &r.paired {
            println!(
                "  {} - {}: mean {:.4} rejects<=0: {}{}",
                p.better,
                p.baseline,
                usdc(p.mean_difference),
                p.conclusion.rejects_nonpositive(),
                if drift && p.better == "reference" {
                    " (implied drift: the reference policy leans with a calibrated drift; read the lead after the drift above)"
                } else {
                    ""
                }
            );
        }
    }
    println!(
        "cancellation-law sensitivity (same seeds; uniform vs from the back of the queue; a range of two assumptions, not a confidence interval):"
    );
    for (base, tail) in CANCEL_LAW_PAIRS {
        let get = |id: &str| {
            means
                .iter()
                .find(|(s, _)| s == id)
                .map(|(_, m)| m.clone())
                .ok_or(format!("scenario {id} missing"))
        };
        let (b, t) = (get(base)?, get(tail)?);
        for ((name, x), (_, y)) in b.iter().zip(&t) {
            println!(
                "  {base:<18} {name:<20} mean uniform {:.4} tail {:.4} range [{:.4}, {:.4}]",
                usdc(*x),
                usdc(*y),
                usdc(x.min(*y)),
                usdc(x.max(*y))
            );
        }
    }
    Ok(())
}

fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(2);
    }
}
