//! 离线账户经济工具（G #58）。基于封口的账户窗口数据计算净财富、
//! 净优势（e_all）、盈亏平衡交易额等经济指标。纯离线计算，不接触
//! 真实账户，不制造合成收益作为生产证据。
use serde::{Deserialize, Serialize};

/// 单个账户评价窗口的输入数据。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInput {
    /// 窗口唯一标识。
    pub id: String,
    /// 窗口起始时间（纳秒）。
    pub start_ns: u64,
    /// 窗口结束时间（纳秒）。
    pub end_ns: u64,
    /// 窗口开始时的可执行退出财富。
    pub start_close_wealth: f64,
    /// 窗口结束时的可执行退出财富。
    pub end_close_wealth: f64,
    /// 窗口期间外部净入金（入金为正）。
    pub external_net_inflow: f64,
    /// 窗口期间运行成本。
    pub operating_cost: f64,
    /// 窗口期间已实现费用。
    pub realized_fees: f64,
    /// 窗口期间已实现资金费。
    pub realized_funding: f64,
    /// 窗口期间全部实际成交名义额（V_all）。
    pub all_execution_notional: f64,
}

/// 单个窗口的经济计算结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowResult {
    pub id: String,
    /// 窗口净财富变化（扣外部入金和运行成本）。
    pub net_wealth_change: f64,
    /// 窗口时长（秒）。
    pub elapsed_seconds: f64,
    /// 每秒净财富变化（USDC/秒）。
    pub usdc_per_second: f64,
    /// 净优势（bp，基于 V_all）。
    pub e_all_bp: Option<f64>,
    /// 盈亏平衡交易额（USDC，仅当 e_all_bp > 0 时有意义）。
    pub break_even_volume_usdc: Option<f64>,
}

/// 多个窗口的汇总经济报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EconomicReport {
    pub policy_version: String,
    pub windows: usize,
    pub elapsed_seconds: f64,
    pub net_wealth_change: f64,
    pub usdc_per_second: f64,
    pub aggregate_e_all_bp: Option<f64>,
    pub total_fees: f64,
    pub total_funding: f64,
    pub total_operating_cost: f64,
    pub total_notional: f64,
}

/// 计算单个窗口的经济指标。
pub fn evaluate_window(input: &WindowInput) -> Result<WindowResult, String> {
    if input.end_ns <= input.start_ns {
        return Err("window end must be after start".into());
    }
    let elapsed = (input.end_ns - input.start_ns) as f64 / 1e9;
    if elapsed <= 0.0 {
        return Err("elapsed time must be positive".into());
    }
    let net_wealth_change =
        input.end_close_wealth - input.start_close_wealth - input.external_net_inflow - input.operating_cost;
    let usdc_per_second = net_wealth_change / elapsed;
    let e_all_bp = if input.all_execution_notional > 0.0 {
        Some(net_wealth_change / input.all_execution_notional * 10000.0)
    } else {
        None
    };
    let break_even_volume_usdc = e_all_bp
        .filter(|&e| e > 0.0)
        .map(|e| input.operating_cost * 10000.0 / e);
    Ok(WindowResult {
        id: input.id.clone(),
        net_wealth_change,
        elapsed_seconds: elapsed,
        usdc_per_second,
        e_all_bp,
        break_even_volume_usdc,
    })
}

/// 汇总多个窗口为经济报告。
pub fn aggregate_report(
    policy_version: &str,
    windows: &[WindowInput],
) -> Result<EconomicReport, String> {
    if windows.is_empty() {
        return Err("at least one window is required".into());
    }
    let mut results = Vec::new();
    let mut elapsed = 0.0;
    let mut net_wealth_change = 0.0;
    let mut total_fees = 0.0;
    let mut total_funding = 0.0;
    let mut total_operating_cost = 0.0;
    let mut total_notional = 0.0;
    let mut e_all_sum = 0.0;
    let mut e_all_count = 0;

    for w in windows {
        let r = evaluate_window(w)?;
        elapsed += r.elapsed_seconds;
        net_wealth_change += r.net_wealth_change;
        total_fees += w.realized_fees;
        total_funding += w.realized_funding;
        total_operating_cost += w.operating_cost;
        total_notional += w.all_execution_notional;
        if let Some(e) = r.e_all_bp {
            e_all_sum += e;
            e_all_count += 1;
        }
        results.push(r);
    }

    let aggregate_e_all_bp = if e_all_count > 0 {
        Some(e_all_sum / e_all_count as f64)
    } else {
        None
    };

    Ok(EconomicReport {
        policy_version: policy_version.to_string(),
        windows: windows.len(),
        elapsed_seconds: elapsed,
        net_wealth_change,
        usdc_per_second: net_wealth_change / elapsed,
        aggregate_e_all_bp,
        total_fees,
        total_funding,
        total_operating_cost,
        total_notional,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evaluate_window_basic() {
        let w = WindowInput {
            id: "w1".into(),
            start_ns: 0,
            end_ns: 10_000_000_000, // 10 seconds
            start_close_wealth: 10000.0,
            end_close_wealth: 10007.0,
            external_net_inflow: 0.0,
            operating_cost: 3.0,
            realized_fees: 1.0,
            realized_funding: 0.0,
            all_execution_notional: 200_000.0,
        };
        let r = evaluate_window(&w).unwrap();
        assert!((r.net_wealth_change - 4.0).abs() < 1e-9);
        assert!((r.usdc_per_second - 0.4).abs() < 1e-9);
        assert!((r.e_all_bp.unwrap() - 0.2).abs() < 1e-9);
        assert!((r.break_even_volume_usdc.unwrap() - 150_000.0).abs() < 1e-6);
    }

    #[test]
    fn aggregate_report_basic() {
        let w1 = WindowInput {
            id: "w1".into(),
            start_ns: 0,
            end_ns: 10_000_000_000,
            start_close_wealth: 10000.0,
            end_close_wealth: 10007.0,
            external_net_inflow: 0.0,
            operating_cost: 3.0,
            realized_fees: 1.0,
            realized_funding: 0.0,
            all_execution_notional: 200_000.0,
        };
        let w2 = WindowInput {
            id: "w2".into(),
            start_ns: 10_000_000_000,
            end_ns: 20_000_000_000,
            start_close_wealth: 10007.0,
            end_close_wealth: 10011.0,
            external_net_inflow: 0.0,
            operating_cost: 3.0,
            realized_fees: 1.0,
            realized_funding: 0.0,
            all_execution_notional: 200_000.0,
        };
        let report = aggregate_report("test-policy", &[w1, w2]).unwrap();
        assert_eq!(report.windows, 2);
        assert!((report.net_wealth_change - 8.0).abs() < 1e-9);
        assert!((report.usdc_per_second - 0.4).abs() < 1e-9);
        assert!((report.aggregate_e_all_bp.unwrap() - 0.2).abs() < 1e-9);
    }
}
