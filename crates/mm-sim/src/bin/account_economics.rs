//! 离线账户经济工具（G #58）。基于封口的账户窗口数据计算净财富、
//! 净优势（e_all）、盈亏平衡交易额等经济指标。纯离线计算，不接触
//! 真实账户，不制造合成收益作为生产证据。
//!
//! 口径（设计 10.1/10.2/11.1）：
//! - 交易净财富 = 期末可执行退出财富 − 期初 − 外部净入金（运行成本前）；
//! - 净财富增量 = 交易净财富 − 未在账本扣除的运行成本；
//! - e_all = 10,000 × 交易净财富 / V_all，V_all=0 时未定义；
//! - V_break_even = 10,000×C/e_all（仅 e_all>0），e_break_even = 10,000×C/V_all。
//!
//! 费用与 Funding 已含在财富里，只列示，不再扣减。窗口必须首尾相接；
//! 未观测区间只能显式声明为 gap，其间财富变化计入汇总并单列。
use serde::{Deserialize, Serialize};
use std::{fs::File, io::Read, path::PathBuf};

#[derive(clap::Parser)]
struct Cli {
    #[arg(long)]
    input: PathBuf,
    #[arg(long)]
    output: Option<PathBuf>,
    #[arg(long, default_value_t = 32_000_000)]
    maximum_bytes: u64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReportInput {
    policy_version: String,
    windows: Vec<WindowInput>,
    #[serde(default)]
    gaps: Vec<GapInput>,
}

fn main() {
    if let Err(e) = run() {
        eprintln!("{e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    use clap::Parser;
    let cli = Cli::parse();
    let mut bytes = Vec::new();
    File::open(&cli.input)
        .map_err(|e| e.to_string())?
        .take(cli.maximum_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| e.to_string())?;
    if bytes.len() as u64 > cli.maximum_bytes {
        return Err("economic input exceeds byte bound".into());
    }
    let request: ReportInput = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let report = aggregate_report(&request.policy_version, &request.windows, &request.gaps)?;
    let mut output = serde_json::to_vec_pretty(&report).map_err(|e| e.to_string())?;
    output.push(b'\n');
    if let Some(path) = cli.output {
        use std::io::Write;
        File::create_new(path)
            .map_err(|e| e.to_string())?
            .write_all(&output)
            .map_err(|e| e.to_string())
    } else {
        use std::io::Write;
        std::io::stdout()
            .lock()
            .write_all(&output)
            .map_err(|e| e.to_string())
    }
}

/// 单个账户评价窗口的输入数据。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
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
    /// 窗口期间未在账本扣除的运行成本。
    pub operating_cost: f64,
    /// 窗口期间已实现费用（已含在财富里；负值为实际确认的返佣）。
    pub realized_fees: f64,
    /// 窗口期间已实现资金费（已含在财富里）。
    pub realized_funding: f64,
    /// 窗口期间全部实际成交名义额（V_all）。
    pub all_execution_notional: f64,
    /// 窗口结束时结果仍未确认的订单数。
    pub unresolved_orders: u64,
    /// 窗口结束时仍未入账确认的费用笔数。
    pub unresolved_fees: u64,
}

/// 两个窗口之间显式声明的未观测区间。期初/期末财富取相邻窗口的端点，
/// 因此区间内的财富变化一定进入汇总。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GapInput {
    pub id: String,
    /// 必须等于前一窗口的 end_ns。
    pub start_ns: u64,
    /// 必须等于后一窗口的 start_ns。
    pub end_ns: u64,
    /// 缺口原因，必填。
    pub reason: String,
    /// 区间内外部净入金（来自账户流水）。
    pub external_net_inflow: f64,
    /// 区间内未在账本扣除的运行成本。
    pub operating_cost: f64,
    /// 区间内全部实际成交名义额（来自账户成交记录；未交易为 0）。
    pub all_execution_notional: f64,
}

/// 一个区间（窗口或缺口）的经济计算结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowResult {
    pub id: String,
    /// 交易净财富变化（扣外部入金，运行成本前）。
    pub trading_wealth_change: f64,
    /// 净财富增量（再扣运行成本）。
    pub net_wealth_change: f64,
    /// 时长（秒）。
    pub elapsed_seconds: f64,
    /// 每秒净财富增量（USDC/秒，运行成本后）。
    pub usdc_per_second: f64,
    /// 净优势（bp，运行成本前，分母 V_all）；V_all=0 时未定义。
    pub e_all_bp: Option<f64>,
    /// 运行成本后的净财富增量 / V_all（bp）。
    pub e_all_after_operating_cost_bp: Option<f64>,
    /// 覆盖本区间运行成本所需成交额（仅 e_all>0）。
    pub break_even_volume_usdc: Option<f64>,
    /// 在本区间成交额下覆盖运行成本所需净优势（bp）。
    pub break_even_e_all_bp: Option<f64>,
}

/// 缺口区间的结果。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GapResult {
    pub reason: String,
    pub result: WindowResult,
}

/// 多个窗口的汇总经济报告。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EconomicReport {
    pub policy_version: String,
    pub windows: usize,
    /// 首窗开始到末窗结束的全部时长，含缺口。
    pub elapsed_seconds: f64,
    /// 交易净财富变化（运行成本前），含缺口。
    pub trading_wealth_change: f64,
    /// 净财富增量（运行成本后），含缺口。
    pub net_wealth_change: f64,
    pub usdc_per_second: f64,
    pub net_wealth_change_per_hour: f64,
    pub net_wealth_change_per_day: f64,
    /// 净优势（bp，运行成本前）。
    pub aggregate_e_all_bp: Option<f64>,
    pub aggregate_e_all_after_operating_cost_bp: Option<f64>,
    pub break_even_volume_usdc: Option<f64>,
    pub break_even_e_all_bp: Option<f64>,
    /// 10,000 × 实际费用 / 已观测窗口的 V_all；缺口内费用未知，其成交额不入分母。
    pub effective_fee_bp: Option<f64>,
    pub total_fees: f64,
    pub total_funding: f64,
    pub total_operating_cost: f64,
    pub total_notional: f64,
    pub total_external_net_inflow: f64,
    /// 缺口内的交易净财富变化合计（已含在上面的汇总里）。
    pub gap_trading_wealth_change: f64,
    pub gap_seconds: f64,
    pub unresolved_orders: u64,
    pub unresolved_fees: u64,
    /// 有缺口或末窗仍有未确认订单/费用时，结论为暂定。
    pub provisional: bool,
    pub window_results: Vec<WindowResult>,
    pub gap_results: Vec<GapResult>,
}

const BP: f64 = 10_000.0;

struct Span<'a> {
    id: &'a str,
    start_ns: u64,
    end_ns: u64,
    start_wealth: f64,
    end_wealth: f64,
    inflow: f64,
    operating_cost: f64,
    notional: f64,
}

fn evaluate_span(span: &Span) -> Result<WindowResult, String> {
    if span.id.is_empty() {
        return Err("window id is required".into());
    }
    if span.end_ns <= span.start_ns {
        return Err(format!("window {}: end must be after start", span.id));
    }
    if [
        span.start_wealth,
        span.end_wealth,
        span.inflow,
        span.operating_cost,
        span.notional,
    ]
    .iter()
    .any(|v| !v.is_finite())
        || span.operating_cost < 0.0
        || span.notional < 0.0
    {
        return Err(format!(
            "window {}: nonfinite or negative economic input",
            span.id
        ));
    }
    let elapsed = (span.end_ns - span.start_ns) as f64 / 1e9;
    let trading = span.end_wealth - span.start_wealth - span.inflow;
    let net = trading - span.operating_cost;
    let (e_all, e_net) = per_notional_bp(trading, net, span.notional);
    let result = WindowResult {
        id: span.id.to_string(),
        trading_wealth_change: trading,
        net_wealth_change: net,
        elapsed_seconds: elapsed,
        usdc_per_second: net / elapsed,
        e_all_bp: e_all,
        e_all_after_operating_cost_bp: e_net,
        break_even_volume_usdc: break_even_volume(span.operating_cost, e_all),
        break_even_e_all_bp: (span.notional > 0.0)
            .then(|| BP * span.operating_cost / span.notional),
    };
    all_finite(&[
        result.trading_wealth_change,
        result.net_wealth_change,
        result.usdc_per_second,
        result.e_all_bp.unwrap_or(0.0),
        result.e_all_after_operating_cost_bp.unwrap_or(0.0),
        result.break_even_volume_usdc.unwrap_or(0.0),
        result.break_even_e_all_bp.unwrap_or(0.0),
    ])?;
    Ok(result)
}

/// (e_all 运行成本前, 运行成本后)；V_all=0 时未定义，不输出无穷。
fn per_notional_bp(trading: f64, net: f64, notional: f64) -> (Option<f64>, Option<f64>) {
    if notional > 0.0 {
        (Some(trading / notional * BP), Some(net / notional * BP))
    } else {
        (None, None)
    }
}

/// 设计 11.1：V_break_even = 10,000*C/e_all，仅 e_all>0。
fn break_even_volume(operating_cost: f64, e_all_bp: Option<f64>) -> Option<f64> {
    e_all_bp
        .filter(|e| *e > 0.0)
        .map(|e| BP * operating_cost / e)
}

fn all_finite(values: &[f64]) -> Result<(), String> {
    if values.iter().all(|v| v.is_finite()) {
        Ok(())
    } else {
        Err("economic result is not finite".into())
    }
}

/// 计算单个窗口的经济指标。
pub fn evaluate_window(input: &WindowInput) -> Result<WindowResult, String> {
    if !input.realized_fees.is_finite() || !input.realized_funding.is_finite() {
        return Err(format!("window {}: nonfinite fee or funding", input.id));
    }
    // 费用不可能超过成交名义额；没有成交就不可能有成交费用。
    if input.realized_fees.abs() > input.all_execution_notional {
        return Err(format!(
            "window {}: realized fees are inconsistent with execution notional",
            input.id
        ));
    }
    evaluate_span(&Span {
        id: &input.id,
        start_ns: input.start_ns,
        end_ns: input.end_ns,
        start_wealth: input.start_close_wealth,
        end_wealth: input.end_close_wealth,
        inflow: input.external_net_inflow,
        operating_cost: input.operating_cost,
        notional: input.all_execution_notional,
    })
}

/// 汇总多个窗口为经济报告。窗口按时间顺序给出；相邻窗口要么首尾相接
/// （时间与财富都相等），要么由一条 gap 精确覆盖其间的时间。
pub fn aggregate_report(
    policy_version: &str,
    windows: &[WindowInput],
    gaps: &[GapInput],
) -> Result<EconomicReport, String> {
    let (first, last) = match (windows.first(), windows.last()) {
        (Some(first), Some(last)) => (first, last),
        _ => return Err("at least one window is required".into()),
    };
    if policy_version.is_empty() {
        return Err("policy version is required".into());
    }
    let mut seen_ids = std::collections::HashSet::new();
    let mut gaps_by_start = std::collections::HashMap::new();
    for gap in gaps {
        if gap.reason.is_empty() {
            return Err(format!("gap {}: reason is required", gap.id));
        }
        if !seen_ids.insert(gap.id.as_str()) || gaps_by_start.insert(gap.start_ns, gap).is_some() {
            return Err("duplicate or overlapping declared gaps".into());
        }
    }

    let mut total_fees = 0.0;
    let mut total_funding = 0.0;
    let mut total_operating_cost = 0.0;
    let mut total_notional = 0.0;
    let mut observed_notional = 0.0;
    let mut total_inflow = 0.0;
    let mut gap_trading = 0.0;
    let mut gap_seconds = 0.0;
    let mut window_results = Vec::with_capacity(windows.len());
    let mut gap_results = Vec::with_capacity(gaps.len());

    for (i, w) in windows.iter().enumerate() {
        if !seen_ids.insert(w.id.as_str()) {
            return Err(format!("duplicate window id {}", w.id));
        }
        if i > 0 {
            let previous = &windows[i - 1];
            if w.start_ns < previous.end_ns {
                return Err(format!("windows {} and {} overlap", previous.id, w.id));
            }
            if w.start_ns == previous.end_ns {
                if w.start_close_wealth != previous.end_close_wealth {
                    return Err(format!(
                        "wealth is discontinuous between contiguous windows {} and {}",
                        previous.id, w.id
                    ));
                }
            } else {
                let gap = gaps_by_start
                    .remove(&previous.end_ns)
                    .filter(|gap| gap.end_ns == w.start_ns)
                    .ok_or_else(|| {
                        format!(
                            "undeclared gap between windows {} and {}",
                            previous.id, w.id
                        )
                    })?;
                let result = evaluate_span(&Span {
                    id: &gap.id,
                    start_ns: gap.start_ns,
                    end_ns: gap.end_ns,
                    start_wealth: previous.end_close_wealth,
                    end_wealth: w.start_close_wealth,
                    inflow: gap.external_net_inflow,
                    operating_cost: gap.operating_cost,
                    notional: gap.all_execution_notional,
                })?;
                gap_trading += result.trading_wealth_change;
                gap_seconds += result.elapsed_seconds;
                total_operating_cost += gap.operating_cost;
                total_notional += gap.all_execution_notional;
                total_inflow += gap.external_net_inflow;
                gap_results.push(GapResult {
                    reason: gap.reason.clone(),
                    result,
                });
            }
        }
        window_results.push(evaluate_window(w)?);
        total_fees += w.realized_fees;
        total_funding += w.realized_funding;
        total_operating_cost += w.operating_cost;
        total_notional += w.all_execution_notional;
        observed_notional += w.all_execution_notional;
        total_inflow += w.external_net_inflow;
    }
    if !gaps_by_start.is_empty() {
        return Err("declared gap does not sit between two windows".into());
    }

    // 汇总直接取首尾端点：中间任何一段财富变化都不可能被漏掉。
    let elapsed = (last.end_ns - first.start_ns) as f64 / 1e9;
    let trading = last.end_close_wealth - first.start_close_wealth - total_inflow;
    let net = trading - total_operating_cost;
    let (aggregate_e_all_bp, aggregate_e_all_after_operating_cost_bp) =
        per_notional_bp(trading, net, total_notional);
    let report = EconomicReport {
        policy_version: policy_version.to_string(),
        windows: windows.len(),
        elapsed_seconds: elapsed,
        trading_wealth_change: trading,
        net_wealth_change: net,
        usdc_per_second: net / elapsed,
        net_wealth_change_per_hour: net / elapsed * 3_600.0,
        net_wealth_change_per_day: net / elapsed * 86_400.0,
        aggregate_e_all_bp,
        aggregate_e_all_after_operating_cost_bp,
        break_even_volume_usdc: break_even_volume(total_operating_cost, aggregate_e_all_bp),
        break_even_e_all_bp: (total_notional > 0.0)
            .then(|| BP * total_operating_cost / total_notional),
        effective_fee_bp: (observed_notional > 0.0).then(|| BP * total_fees / observed_notional),
        total_fees,
        total_funding,
        total_operating_cost,
        total_notional,
        total_external_net_inflow: total_inflow,
        gap_trading_wealth_change: gap_trading,
        gap_seconds,
        // 取末端边界：更早的未决项要么已对账，要么仍在末窗计数里。
        unresolved_orders: last.unresolved_orders,
        unresolved_fees: last.unresolved_fees,
        provisional: !gap_results.is_empty()
            || last.unresolved_orders > 0
            || last.unresolved_fees > 0,
        window_results,
        gap_results,
    };
    all_finite(&[
        report.trading_wealth_change,
        report.net_wealth_change,
        report.usdc_per_second,
        report.net_wealth_change_per_hour,
        report.net_wealth_change_per_day,
        report.total_fees,
        report.total_funding,
        report.total_operating_cost,
        report.total_notional,
        report.total_external_net_inflow,
        report.gap_trading_wealth_change,
        report.aggregate_e_all_bp.unwrap_or(0.0),
        report
            .aggregate_e_all_after_operating_cost_bp
            .unwrap_or(0.0),
        report.break_even_volume_usdc.unwrap_or(0.0),
        report.break_even_e_all_bp.unwrap_or(0.0),
        report.effective_fee_bp.unwrap_or(0.0),
    ])?;
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn window(id: &str, start_ns: u64, start: f64, end: f64) -> WindowInput {
        WindowInput {
            id: id.into(),
            start_ns,
            end_ns: start_ns + 1_000_000_000,
            start_close_wealth: start,
            end_close_wealth: end,
            external_net_inflow: 0.0,
            operating_cost: 3.0,
            realized_fees: 0.0,
            realized_funding: 0.0,
            all_execution_notional: 200_000.0,
            unresolved_orders: 0,
            unresolved_fees: 0,
        }
    }

    const DAY_NS: u64 = 86_400_000_000_000;

    /// Audit g1-12: wealth falls 1010 -> 900 in an unreported day.
    fn windows_with_hole() -> [WindowInput; 2] {
        [
            window("a", 0, 1000.0, 1010.0),
            window("b", DAY_NS, 900.0, 910.0),
        ]
    }

    fn hole(notional: f64) -> GapInput {
        GapInput {
            id: "g".into(),
            start_ns: 1_000_000_000,
            end_ns: DAY_NS,
            reason: "collector down".into(),
            external_net_inflow: 0.0,
            operating_cost: 0.0,
            all_execution_notional: notional,
        }
    }

    #[test]
    fn e_all_is_before_operating_cost() {
        // Design 10.1(2): (1007 - 1000) / 200000 * 10000 = 0.35 bp.
        let r = evaluate_window(&window("a", 0, 1000.0, 1007.0)).unwrap();
        assert!(close(r.trading_wealth_change, 7.0));
        assert!(close(r.net_wealth_change, 4.0));
        assert!(close(r.usdc_per_second, 4.0));
        assert!(close(r.e_all_bp.unwrap(), 0.35));
        assert!(close(r.e_all_after_operating_cost_bp.unwrap(), 0.2));
    }

    #[test]
    fn break_even_matches_design_11_1() {
        // Design 11.2: C=3, V=200000 -> e_break_even 0.15 bp; e=0.35 bp ->
        // V_break_even = 10000*3/0.35.
        let r = evaluate_window(&window("a", 0, 1000.0, 1007.0)).unwrap();
        assert!(close(r.break_even_e_all_bp.unwrap(), 0.15));
        assert!((r.break_even_volume_usdc.unwrap() - 30_000.0 / 0.35).abs() < 1e-6);
        // P = V*e/10000 - C reproduces the net change.
        assert!(close(
            200_000.0 * r.e_all_bp.unwrap() / BP - 3.0,
            r.net_wealth_change
        ));
        // e_all <= 0: no volume covers the fixed cost.
        let flat = evaluate_window(&window("a", 0, 1000.0, 1000.0)).unwrap();
        assert_eq!(flat.break_even_volume_usdc, None);
        let losing = evaluate_window(&window("a", 0, 1000.0, 999.0)).unwrap();
        assert_eq!(losing.break_even_volume_usdc, None);
        assert!(close(losing.e_all_bp.unwrap(), -0.05));
    }

    #[test]
    fn zero_notional_leaves_e_all_undefined() {
        let mut w = window("a", 0, 1000.0, 1001.0);
        w.all_execution_notional = 0.0;
        let r = evaluate_window(&w).unwrap();
        assert_eq!(r.e_all_bp, None);
        assert_eq!(r.e_all_after_operating_cost_bp, None);
        assert_eq!(r.break_even_volume_usdc, None);
        assert_eq!(r.break_even_e_all_bp, None);
    }

    #[test]
    fn contiguous_windows_aggregate_over_total_notional() {
        let mut second = window("b", 1_000_000_000, 1007.0, 1011.0);
        second.all_execution_notional = 600_000.0;
        second.realized_fees = 16.0;
        let report =
            aggregate_report("v1", &[window("a", 0, 1000.0, 1007.0), second], &[]).unwrap();
        assert_eq!(report.windows, 2);
        assert!(close(report.trading_wealth_change, 11.0));
        assert!(close(report.net_wealth_change, 5.0));
        assert!(close(report.usdc_per_second, 2.5));
        assert!(close(report.net_wealth_change_per_day, 2.5 * 86_400.0));
        // 11 / 800000, not the mean of per-window ratios.
        assert!(close(report.aggregate_e_all_bp.unwrap(), 0.1375));
        assert!(close(
            report.aggregate_e_all_after_operating_cost_bp.unwrap(),
            0.0625
        ));
        assert!(close(report.break_even_e_all_bp.unwrap(), 0.075));
        assert!((report.break_even_volume_usdc.unwrap() - 60_000.0 / 0.1375).abs() < 1e-6);
        assert!(close(report.effective_fee_bp.unwrap(), 0.2));
        assert!(!report.provisional);
        assert!(report.gap_results.is_empty());
    }

    #[test]
    fn loss_between_windows_cannot_disappear() {
        let error = aggregate_report("p", &windows_with_hole(), &[]).unwrap_err();
        assert!(error.contains("undeclared gap"), "{error}");
    }

    #[test]
    fn declared_gap_carries_its_wealth_change_into_the_totals() {
        let report = aggregate_report("p", &windows_with_hole(), &[hole(0.0)]).unwrap();
        // 910 - 1000 = -90 before cost; the two windows alone would show +20.
        assert!(close(report.trading_wealth_change, -90.0));
        assert!(close(report.net_wealth_change, -96.0));
        assert!(close(report.gap_trading_wealth_change, -110.0));
        assert!(close(report.aggregate_e_all_bp.unwrap(), -2.25));
        assert_eq!(report.break_even_volume_usdc, None);
        assert!(report.provisional);
        assert_eq!(report.gap_results.len(), 1);
        assert_eq!(report.gap_results[0].reason, "collector down");
        assert!(close(
            report.gap_results[0].result.net_wealth_change,
            -110.0
        ));
        assert!(close(report.elapsed_seconds, 86_401.0));
        assert!(close(report.gap_seconds, 86_399.0));
        // Parts add up to the whole.
        let parts: f64 = report
            .window_results
            .iter()
            .map(|r| r.net_wealth_change)
            .chain(
                report
                    .gap_results
                    .iter()
                    .map(|g| g.result.net_wealth_change),
            )
            .sum();
        assert!(close(parts, report.net_wealth_change));
    }

    #[test]
    fn gap_inflow_cost_and_notional_are_accounted() {
        let mut gap = hole(100_000.0);
        gap.external_net_inflow = -100.0; // withdrawal explains most of the drop
        gap.operating_cost = 2.0;
        let mut windows = windows_with_hole();
        windows[0].realized_fees = 20.0;
        let report = aggregate_report("p", &windows, &[gap]).unwrap();
        // Gap fees are unknown, so gap notional must not dilute the fee rate:
        // 20 / 400000, not 20 / 500000.
        assert!(close(report.effective_fee_bp.unwrap(), 0.5));
        assert!(close(report.trading_wealth_change, 10.0));
        assert!(close(report.net_wealth_change, 2.0));
        assert!(close(report.gap_trading_wealth_change, -10.0));
        assert!(close(report.total_notional, 500_000.0));
        assert!(close(report.aggregate_e_all_bp.unwrap(), 0.2));
    }

    #[test]
    fn gap_must_exactly_fill_the_hole() {
        let windows = windows_with_hole();
        let mut late = hole(0.0);
        late.start_ns += 1;
        assert!(aggregate_report("p", &windows, &[late]).is_err());
        let mut short = hole(0.0);
        short.end_ns -= 1;
        assert!(aggregate_report("p", &windows, &[short]).is_err());
        let mut unexplained = hole(0.0);
        unexplained.reason.clear();
        assert!(aggregate_report("p", &windows, &[unexplained]).is_err());
        let mut twin = hole(0.0);
        twin.id = "g2".into();
        assert!(aggregate_report("p", &windows, &[hole(0.0), twin]).is_err());
        let mut same_id = hole(0.0);
        same_id.id = "a".into();
        assert!(aggregate_report("p", &windows, &[same_id]).is_err());
        // A gap where the windows are already contiguous hides nothing, but is wrong.
        let contiguous = [
            window("a", 0, 1000.0, 1010.0),
            window("b", 1_000_000_000, 1010.0, 1020.0),
        ];
        assert!(aggregate_report("p", &contiguous, &[hole(0.0)]).is_err());
    }

    #[test]
    fn contiguous_time_with_a_wealth_jump_is_rejected() {
        let windows = [
            window("a", 0, 1000.0, 1010.0),
            window("b", 1_000_000_000, 900.0, 910.0),
        ];
        let error = aggregate_report("p", &windows, &[]).unwrap_err();
        assert!(error.contains("discontinuous"), "{error}");
    }

    #[test]
    fn overlap_disorder_and_duplicates_are_rejected() {
        let a = window("a", 0, 1000.0, 1010.0);
        let overlap = window("b", 500_000_000, 1010.0, 1020.0);
        assert!(aggregate_report("p", &[a.clone(), overlap], &[]).is_err());
        let b = window("b", 1_000_000_000, 1010.0, 1020.0);
        assert!(aggregate_report("p", &[b.clone(), a.clone()], &[]).is_err());
        let duplicate = window("a", 1_000_000_000, 1010.0, 1020.0);
        assert!(aggregate_report("p", &[a.clone(), duplicate], &[]).is_err());
        assert!(aggregate_report("p", &[], &[]).is_err());
        assert!(aggregate_report("", &[a, b], &[]).is_err());
    }

    #[test]
    fn inconsistent_window_inputs_are_rejected() {
        let base = window("a", 0, 1000.0, 1007.0);
        let cases: [fn(&mut WindowInput); 9] = [
            |w| w.end_ns = w.start_ns,
            |w| w.id.clear(),
            |w| w.start_close_wealth = f64::NAN,
            |w| w.end_close_wealth = f64::INFINITY,
            |w| w.operating_cost = -1.0,
            |w| w.all_execution_notional = -1.0,
            |w| w.realized_funding = f64::NAN,
            // Fees without executions, or larger than everything traded.
            |w| {
                w.all_execution_notional = 0.0;
                w.realized_fees = 1.0;
            },
            |w| w.realized_fees = -200_001.0,
        ];
        for (i, change) in cases.iter().enumerate() {
            let mut w = base.clone();
            change(&mut w);
            assert!(evaluate_window(&w).is_err(), "case {i} accepted");
        }
        // Overflow to infinity is an error, not a number.
        let mut huge = base;
        huge.start_close_wealth = -f64::MAX;
        huge.end_close_wealth = f64::MAX;
        assert!(evaluate_window(&huge).is_err());
    }

    #[test]
    fn unresolved_items_at_the_final_boundary_make_the_report_provisional() {
        let mut first = window("a", 0, 1000.0, 1010.0);
        first.unresolved_orders = 2; // reconciled by the next window
        let second = window("b", 1_000_000_000, 1010.0, 1020.0);
        let settled = aggregate_report("p", &[first.clone(), second.clone()], &[]).unwrap();
        assert!(!settled.provisional);
        let mut open = second;
        open.unresolved_fees = 1;
        let report = aggregate_report("p", &[first, open], &[]).unwrap();
        assert!(report.provisional);
        assert_eq!(report.unresolved_fees, 1);
    }

    #[test]
    fn unknown_or_missing_input_fields_are_rejected() {
        let good = serde_json::json!({
            "policy_version": "p",
            "windows": [serde_json::to_value(window("a", 0, 1000.0, 1007.0)).unwrap()]
        });
        serde_json::from_value::<ReportInput>(good.clone()).unwrap();
        let mut extra = good.clone();
        extra["source_sha256"] = "zz".into();
        assert!(serde_json::from_value::<ReportInput>(extra).is_err());
        let mut typo = good.clone();
        typo["windows"][0]["unresolved_fee"] = 3.into();
        assert!(serde_json::from_value::<ReportInput>(typo).is_err());
        let mut missing = good;
        missing["windows"][0]
            .as_object_mut()
            .unwrap()
            .remove("unresolved_orders");
        assert!(serde_json::from_value::<ReportInput>(missing).is_err());
    }
}
