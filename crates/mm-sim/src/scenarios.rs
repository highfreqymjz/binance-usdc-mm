//! Scenario test matrix (chapter 14 §5).
//!
//! Structured market micro-structure and infrastructure fault scenarios.
//! Expectations are not pre-written as trading rules; each scenario is an
//! independent environment in which QVI decisions are compared against a
//! finite POMDP oracle or a fairness/economic criterion.

use crate::{
    EventKind, SimTime,
    generators::{
        AdversarialGenerator, EmpiricalGenerator, GeneratorConfig, MarketGenerator,
        ModelConsistentGenerator,
    },
    network::{NetworkFault, NetworkSimulator},
};
use serde::{Deserialize, Serialize};
use trading_types::Result;

/// One scenario environment: generator, network fault, duration, and the
/// criterion used to judge decisions in it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scenario {
    pub id: String,
    pub description: String,
    pub generator: GeneratorKind,
    pub fault: NetworkFault,
    pub duration_ns: u64,
    pub review_interval_ns: u64,
    /// Upper bound on acceptable path loss (USDC atoms) for this scenario.
    pub max_path_loss: Option<f64>,
    /// Whether the scenario requires oracle agreement (decision correctness).
    pub require_oracle: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum GeneratorKind {
    ModelConsistent(GeneratorConfig),
    Empirical(Vec<EmpiricalStep>),
    Adversarial(GeneratorConfig),
}

impl GeneratorKind {
    pub fn reference(&self) -> f64 {
        match self {
            GeneratorKind::ModelConsistent(c) => c.reference,
            GeneratorKind::Empirical(_) => 100_000_000.0,
            GeneratorKind::Adversarial(c) => c.reference,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmpiricalStep {
    pub t_ns: u64,
    pub side: i8,
    pub price: i64,
    pub quantity: i64,
    pub kind: EventKind,
}

impl Scenario {
    /// Build the standard scenario matrix from chapter 14 §5.
    pub fn standard_matrix(seed: u64) -> Vec<Self> {
        let base = GeneratorConfig {
            reference: 100_000_000.0,
            tick: 100,
            lot: 1,
            depth_per_level: 100,
            levels: 10,
            arrival_rate: 50.0,
            cancel_rate: 5.0,
            trade_rate: 20.0,
            volatility: 0.001,
            seed,
        };
        vec![
            Scenario {
                id: "normal_low_volatility".into(),
                description: "正常低波动、稳定价差: 能否识别真实费用后的 Maker 优势".into(),
                generator: GeneratorKind::ModelConsistent(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: true,
            },
            Scenario {
                id: "single_sided_rally".into(),
                description: "单边持续上涨: 卖单成交后能否避免过量空头敞口".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: Some(5_000_000.0),
                require_oracle: true,
            },
            Scenario {
                id: "single_sided_decline".into(),
                description: "单边持续下跌: 买单成交后能否控制库存尾损".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: Some(5_000_000.0),
                require_oracle: true,
            },
            Scenario {
                id: "two_sided_oscillation".into(),
                description: "高频双向震荡: 能否利用价差又避免无价值撤改".into(),
                generator: GeneratorKind::ModelConsistent(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 50_000_000,
                max_path_loss: None,
                require_oracle: true,
            },
            Scenario {
                id: "order_flow_imbalance".into(),
                description: "强烈 Order Flow Imbalance: 能否识别价格方向与被动成交的逆向选择"
                    .into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: true,
            },
            Scenario {
                id: "bbo_exhaustion".into(),
                description: "BBO 瞬间耗尽: 能否处理多档跳价与撤单竞态".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::LatencySpike {
                    extra_ns: 5_000_000,
                },
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: true,
            },
            Scenario {
                id: "liquidity_vanishes".into(),
                description: "流动性突然消失: 能否正确估计平仓成本及未知深度".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 200_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
            Scenario {
                id: "extreme_volatility".into(),
                description: "极端波动与成交聚集: Hawkes 记忆、联合核和计算是否保持有效".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::LatencySpike {
                    extra_ns: 20_000_000,
                },
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: true,
            },
            Scenario {
                id: "single_side_queue_congestion".into(),
                description: "单侧队列拥堵: Queue Posterior 能否反映后排订单价值下降".into(),
                generator: GeneratorKind::ModelConsistent(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: true,
            },
            Scenario {
                id: "fill_markout_negative_correlation".into(),
                description: "成交与价格高度负相关: 是否避免高成交率但负 Markout 的报价".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: true,
            },
            Scenario {
                id: "funding_window".into(),
                description: "Funding 前后: 是否正确计入实际结算风险与现金流".into(),
                generator: GeneratorKind::ModelConsistent(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 300_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
            Scenario {
                id: "mark_mid_divergence".into(),
                description: "Mark 与 Mid 明显偏离: 是否区分财富估值、可执行退出与保证金约束"
                    .into(),
                generator: GeneratorKind::ModelConsistent(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
            Scenario {
                id: "competitive_quotes".into(),
                description: "其他交易者竞争报价: 是否考虑排队优先权被抢占及订单失效".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::LatencySpike {
                    extra_ns: 10_000_000,
                },
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: true,
            },
            Scenario {
                id: "mechanism_change".into(),
                description: "市场机制突然变化: 是否识别超出模型支持域并停止新增风险".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
        ]
    }

    /// Infrastructure fault scenarios (chapter 14 §5).
    pub fn fault_matrix(seed: u64) -> Vec<Self> {
        let base = GeneratorConfig {
            reference: 100_000_000.0,
            tick: 100,
            lot: 1,
            depth_per_level: 100,
            levels: 10,
            arrival_rate: 50.0,
            cancel_rate: 5.0,
            trade_rate: 20.0,
            volatility: 0.001,
            seed,
        };
        vec![
            Scenario {
                id: "snapshot_delta_gap".into(),
                description: "Snapshot/Delta 缺口: 不允许使用已失效的 Book 报价".into(),
                generator: GeneratorKind::ModelConsistent(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
            Scenario {
                id: "duplicate_reorder".into(),
                description: "重复或乱序消息: 不重复应用，不伪造市场事件".into(),
                generator: GeneratorKind::ModelConsistent(base.clone()),
                fault: NetworkFault::Reorder { window: 5 },
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
            Scenario {
                id: "public_private_unsync".into(),
                description: "行情与私有回报不同步: 不使用未来事实，UNKNOWN 保留".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::LatencySpike {
                    extra_ns: 50_000_000,
                },
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
            Scenario {
                id: "post_timeout".into(),
                description: "Post 已发送但超时: 不凭超时重新发出可能重复的订单".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::Drop {
                    until: SimTime(10_000_000_000),
                },
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
            Scenario {
                id: "cancel_pending_fill".into(),
                description: "CancelPending 期间成交: 正确更新实际库存及后续风险".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
            Scenario {
                id: "wal_write_failure".into(),
                description: "WAL 写入失败: 不绕过持久准入发送新增风险".into(),
                generator: GeneratorKind::ModelConsistent(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
            Scenario {
                id: "cpu_saturation".into(),
                description: "CPU 被行情占满: 安全任务具有独立的调度机会".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::LatencySpike {
                    extra_ns: 100_000_000,
                },
                duration_ns: 60_000_000_000,
                review_interval_ns: 1_000_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
            Scenario {
                id: "rest_rate_limit".into(),
                description: "REST 429/限流: 保留恢复和风险处置所需预算".into(),
                generator: GeneratorKind::ModelConsistent(base.clone()),
                fault: NetworkFault::None,
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
            Scenario {
                id: "deadman_renewal_failure".into(),
                description: "Deadman 续期失败: 根据故障范围停止新风险、进入保护与对账".into(),
                generator: GeneratorKind::ModelConsistent(base.clone()),
                fault: NetworkFault::Drop {
                    until: SimTime(u64::MAX),
                },
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
            Scenario {
                id: "private_flow_drop".into(),
                description: "私有流断线且持仓未知: 不根据陈旧库存继续做市".into(),
                generator: GeneratorKind::Adversarial(base.clone()),
                fault: NetworkFault::Drop {
                    until: SimTime(u64::MAX),
                },
                duration_ns: 60_000_000_000,
                review_interval_ns: 100_000_000,
                max_path_loss: None,
                require_oracle: false,
            },
        ]
    }

    pub fn all(seed: u64) -> Vec<Self> {
        let mut all = Self::standard_matrix(seed);
        all.extend(Self::fault_matrix(seed));
        all
    }

    pub fn build_generator(&self) -> Result<Box<dyn MarketGenerator + 'static>> {
        match &self.generator {
            GeneratorKind::ModelConsistent(c) => {
                Ok(Box::new(ModelConsistentGenerator::new(c.clone())?)
                    as Box<dyn MarketGenerator + 'static>)
            }
            GeneratorKind::Empirical(steps) => Ok(Box::new(EmpiricalGenerator::new(
                base_config(),
                steps.clone(),
            )?)
                as Box<dyn MarketGenerator + 'static>),
            GeneratorKind::Adversarial(c) => Ok(Box::new(AdversarialGenerator::new(c.clone())?)
                as Box<dyn MarketGenerator + 'static>),
        }
    }

    pub fn build_network(&self) -> NetworkSimulator {
        NetworkSimulator::with_fault(self.fault)
    }
}

fn base_config() -> GeneratorConfig {
    GeneratorConfig {
        reference: 100_000_000.0,
        tick: 100,
        lot: 1,
        depth_per_level: 100,
        levels: 10,
        arrival_rate: 50.0,
        cancel_rate: 5.0,
        trade_rate: 20.0,
        volatility: 0.001,
        seed: 0,
    }
}

/// Outcome of running one scenario: path wealth, fills, decisions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScenarioResult {
    pub scenario_id: String,
    pub start_wealth: f64,
    pub end_wealth: f64,
    pub path_loss: f64,
    pub fills: usize,
    pub decisions: usize,
    pub oracle_agreements: usize,
    pub oracle_disagreements: usize,
    pub max_queue_ahead: i64,
    pub network_stats: crate::network::NetworkStats,
}
