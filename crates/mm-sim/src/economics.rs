//! Economic evidence: five-layer validation (chapter 14 §7).
//!
//! Not evidence: see the crate documentation (no own orders, fabricated
//! baselines). Nothing here may be cited as acceptance.
//!
//! Layer 1: simulated resolved wealth per physical path.
//! Layer 2: comparison against baselines (No Trade, Simple Maker, Inventory-sensitive).
//! Layer 3: real-market calibration (joint law vs simulated joint law).
//! Layer 4: real order experiment design (shadow + authorized live).
//! Layer 5: statistical test of net incremental wealth > 0.

use serde::{Deserialize, Serialize};
use trading_types::Result;

/// Fully resolved wealth for one physical simulation path (chapter 14 §7.1).
///
/// W_resolved = final realizable cash + asset value - all remaining exit costs,
/// computed on a single physical path, never by summing independent predictions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedWealth {
    pub path_id: u64,
    pub start_cash: i128,
    pub end_cash: i128,
    pub end_inventory: i64,
    pub exit_price: f64,
    pub exit_cost: f64,
    pub fees: f64,
    pub funding: f64,
    pub operating_cost: f64,
    /// W_resolved = end_cash + exit_value - exit_cost.
    pub resolved: f64,
    pub start_wealth: f64,
    /// J(pi) = W_resolved - W_start - C_operation.
    pub net_increment: f64,
}

impl ResolvedWealth {
    pub fn settle(params: SettleParams) -> Result<Self> {
        let SettleParams {
            path_id,
            start_cash,
            end_cash,
            end_inventory,
            exit_price,
            tick_lot_value,
            taker_fee,
            fees,
            funding,
            operating_cost,
            start_mark_wealth,
        } = params;
        let exit_value = end_inventory as f64 * exit_price * tick_lot_value;
        let exit_cost = exit_value.abs() * taker_fee;
        let resolved = end_cash as f64 + exit_value - exit_cost;
        let net_increment = resolved - start_mark_wealth - operating_cost;
        Ok(Self {
            path_id,
            start_cash,
            end_cash,
            end_inventory,
            exit_price,
            exit_cost,
            fees,
            funding,
            operating_cost,
            resolved,
            start_wealth: start_mark_wealth,
            net_increment,
        })
    }
}

/// Parameters for [`ResolvedWealth::settle`], keeping the call site tidy.
#[derive(Debug, Clone, Copy)]
pub struct SettleParams {
    pub path_id: u64,
    pub start_cash: i128,
    pub end_cash: i128,
    pub end_inventory: i64,
    pub exit_price: f64,
    pub tick_lot_value: f64,
    pub taker_fee: f64,
    pub fees: f64,
    pub funding: f64,
    pub operating_cost: f64,
    pub start_mark_wealth: f64,
}

/// Baseline kinds for layer 2 comparison.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Baseline {
    NoTrade,
    SimpleMaker,
    InventorySensitiveMaker,
    FullQVI,
}

/// Result of running one policy in one environment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyResult {
    pub policy: String,
    pub scenario: String,
    pub mean_net_increment: f64,
    pub standard_error: f64,
    pub path_count: usize,
    pub worst_path_loss: f64,
    pub fill_rate: f64,
    pub mean_fees: f64,
    pub mean_funding: f64,
    pub operating_cost: f64,
}

/// Layer 2: compare policies on identical environments and cost/risk contract.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BaselineComparison {
    pub results: Vec<PolicyResult>,
    /// Delta J = J_QVI - J_baseline per baseline.
    pub delta_over_no_trade: Option<f64>,
    pub delta_over_simple_maker: Option<f64>,
    pub delta_over_inventory_sensitive: Option<f64>,
}

impl BaselineComparison {
    pub fn add(&mut self, result: PolicyResult) {
        self.results.push(result.clone());
        if result.policy == "Full QVI" {
            self.delta_over_no_trade = self
                .results
                .iter()
                .find(|r| r.policy == "No Trade")
                .map(|r| result.mean_net_increment - r.mean_net_increment);
            self.delta_over_simple_maker = self
                .results
                .iter()
                .find(|r| r.policy == "Simple Maker")
                .map(|r| result.mean_net_increment - r.mean_net_increment);
            self.delta_over_inventory_sensitive = self
                .results
                .iter()
                .find(|r| r.policy == "Inventory Sensitive Maker")
                .map(|r| result.mean_net_increment - r.mean_net_increment);
        }
    }

    /// Is QVI strictly better than every baseline on this environment?
    pub fn qvi_dominates(&self) -> bool {
        self.delta_over_no_trade.unwrap_or(0.0) > 0.0
            && self.delta_over_simple_maker.unwrap_or(0.0) > 0.0
            && self.delta_over_inventory_sensitive.unwrap_or(0.0) > 0.0
    }
}

/// Joint calibration observation for layer 3: P(fill, markout, depth_change | history, action).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationObservation {
    pub history_hash: String,
    pub action: String,
    pub fill: bool,
    pub markout_bps: f64,
    pub depth_change: i64,
    pub latency_ms: f64,
}

/// Layer 3: calibration agreement between simulated and real joint law.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CalibrationReport {
    pub simulated_rows: usize,
    pub real_rows: usize,
    /// Maximum absolute difference in conditional fill probability.
    pub max_fill_prob_diff: f64,
    /// Maximum absolute difference in conditional markout.
    pub max_markout_diff_bps: f64,
    pub kl_divergence: f64,
    pub passed: bool,
}

/// Layer 5: statistical test of net incremental wealth.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WealthTest {
    /// H0: `E[net_increment] <= 0`.
    pub mean: f64,
    pub standard_error: f64,
    pub n_eff: usize,
    /// One-sided 95% lower confidence bound (normal approximation example).
    pub lower_bound: f64,
    /// Reject H0 at 5% (lower_bound > 0).
    pub reject_zero: bool,
    /// Block method used for dependent samples.
    pub block_method: String,
}

impl WealthTest {
    /// Normal-approximation one-sided lower bound (example only, chapter 14 §7.5).
    /// Not valid for arbitrary correlated heavy-tailed PnL; use blocks/e-process
    /// for live data.
    pub fn normal_approximation(values: &[f64]) -> Result<Self> {
        if values.is_empty() {
            return Err("no samples".into());
        }
        let n = values.len();
        let mean = values.iter().sum::<f64>() / n as f64;
        let variance =
            values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n as f64 - 1.0).max(1.0);
        let se = (variance / n as f64).sqrt();
        let lower_bound = mean - 1.645 * se;
        Ok(Self {
            mean,
            standard_error: se,
            n_eff: n,
            lower_bound,
            reject_zero: lower_bound > 0.0,
            block_method: "independent (example)".into(),
        })
    }
}

/// Five-layer economic verdict for one policy/version.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EconomicVerdict {
    pub policy_version: String,
    /// Layer 1: resolved wealth evidence present.
    pub layer1_resolved_wealth: bool,
    /// Layer 2: QVI beats baselines.
    pub layer2_baseline_delta: Option<BaselineComparison>,
    /// Layer 3: real-market calibration.
    pub layer3_calibration: Option<CalibrationReport>,
    /// Layer 4: real order experiment authorized.
    pub layer4_live_experiment: bool,
    /// Layer 5: statistical net incremental wealth > 0.
    pub layer5_wealth_test: Option<WealthTest>,
    /// Overall: economic effectiveness NOT established unless all applicable layers pass.
    pub economic_effective: bool,
    pub reason: String,
}

impl EconomicVerdict {
    pub fn pending(policy_version: &str) -> Self {
        Self {
            policy_version: policy_version.into(),
            layer1_resolved_wealth: false,
            layer2_baseline_delta: None,
            layer3_calibration: None,
            layer4_live_experiment: false,
            layer5_wealth_test: None,
            economic_effective: false,
            reason: "no economic evidence yet".into(),
        }
    }

    pub fn finalize(mut self) -> Self {
        let mut ok = self.layer1_resolved_wealth;
        ok = ok
            && self
                .layer2_baseline_delta
                .as_ref()
                .is_some_and(|c| c.qvi_dominates());
        // Layer 3 and 4 are required for live deployment claims but optional for
        // simulation-only claims; mark them explicitly.
        self.economic_effective = ok;
        self.reason = if ok {
            "simulated economic advantage established over baselines".into()
        } else {
            "economic advantage not established".into()
        };
        self
    }
}
