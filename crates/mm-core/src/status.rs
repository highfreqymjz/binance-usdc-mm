//! Inspectable deterministic core status; no remote metrics dependency.
use crate::{
    Result,
    control::select::Choice,
    engine::{CommandStatus, DecisionRecord, State},
};
use serde::{Deserialize, Serialize};
/// 运行语义分级：任意层失败即停在该层，下层不再评估。
/// 终端与告警必须明确显示不同结论，不能用一个绿色 Healthy 代替全部。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StatusSemantic {
    /// 进程正在运行、WAL 可写、无 fatal stop。
    ProcessAlive,
    /// public/depth、public/markPrice、server time 水位在 TTL 内，
    /// 无 book invalid，无 identified gap。
    FeedsHealthy,
    /// model_fault/model_unavailable 为空、市场状态未降级、控制快照已安装
    /// 且最近一次决策仍绑定当前模型与快照。
    ModelSupported,
    /// ModelSupported 成立、账户已核账、费率可用、预算 ready、
    /// 最近决策的计划仍成立：已提交的命令仍有效且风险门通过，未提交的
    /// 计划在决策的合法域内（check_decision_plan_now）。
    ExecutionAuthorized,
    /// ExecutionAuthorized 成立、快照资格允许经济动作、无 halt：
    /// 可以正常新增做市风险。
    SafeToAddRisk,
}
impl StatusSemantic {
    /// 数值优先级，越高越强：能安全新增风险必须先通过所有下层。
    pub fn level(self) -> u8 {
        match self {
            StatusSemantic::ProcessAlive => 1,
            StatusSemantic::FeedsHealthy => 2,
            StatusSemantic::ModelSupported => 3,
            StatusSemantic::ExecutionAuthorized => 4,
            StatusSemantic::SafeToAddRisk => 5,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            StatusSemantic::ProcessAlive => "process_alive",
            StatusSemantic::FeedsHealthy => "feeds_healthy",
            StatusSemantic::ModelSupported => "model_supported",
            StatusSemantic::ExecutionAuthorized => "execution_authorized",
            StatusSemantic::SafeToAddRisk => "safe_to_add_risk",
        }
    }
}
fn fresh_feed(feed: &crate::health::FeedHealth, now_ns: u64) -> bool {
    feed.last_receive_ns.is_some_and(|at| at <= now_ns) && feed.is_healthy(now_ns)
}

fn fresh_authority(state: &State, endpoint: &str, now_ns: u64) -> bool {
    !state.authority_faults.contains_key(endpoint)
        && state.authority_sources.get(endpoint).is_some_and(|proof| {
            proof.receive_ns <= now_ns
                && proof.valid_until_ns.is_some_and(|until| now_ns < until)
                && (endpoint != "/fapi/v1/time"
                    || proof.wall_time_ns.is_some()
                        && proof.clock_offset_ms.is_some_and(|(lo, hi)| lo <= hi))
        })
}

/// A stored decision describes its original facts. Status must not present
/// its conclusions as current after a fill, a model or snapshot change, or
/// an elapsed review. Checking these identities evaluates nothing.
fn decision_current(state: &State, record: &DecisionRecord, now_ns: u64) -> Result<bool> {
    let Some(model) = &state.model else {
        return Ok(false);
    };
    Ok(record.decision.model_sha256 == model.sha256()?
        && state.decision_basis_sha256(now_ns)
            .is_ok_and(|basis| basis == record.decision.basis_sha256)
        && record.decision.now_ns <= now_ns
        && now_ns < record.review_ns
        && record.execution_signature == state.execution_signature()?)
}

fn feed_blocker(state: &State, now_ns: u64) -> Option<&'static str> {
    if now_ns < state.clock_ns { return Some("clock_regression"); }
    if state.halted.contains(crate::engine::SHUTDOWN_HALT) { return Some("shutdown"); }
    let Some(health) = &state.system_health else { return Some("system_health_missing") };
    for (name, feed) in [("book", &health.book), ("trade", &health.trade), ("reference", &health.reference)] {
        if !fresh_feed(feed, now_ns) { return Some(name); }
    }
    for source in ["public/depth", "public/aggTrade", "public/bookTicker", "public/markPrice"] {
        if !state.public_sources.get(source).is_some_and(|cursor|
            cursor.last_receive_ns <= now_ns && !cursor.identified_gap())
        {
            return Some(source);
        }
    }
    if state.book.invalid.is_some() { return Some("book_invalid"); }
    if state.public_sources.get("public/depth").is_some_and(|cursor| cursor.gap.is_some()) {
        return Some("depth_bridge");
    }
    (!fresh_authority(state, "/fapi/v1/time", now_ns)).then_some("/fapi/v1/time")
}

fn evaluate_semantic_at(
    state: &State,
    now_ns: u64,
    safety: &crate::safety::Safety,
    last_decision_current: bool,
) -> StatusSemantic {
    if feed_blocker(state, now_ns).is_some() {
        return StatusSemantic::ProcessAlive;
    }
    let Some(record) = &state.last_decision else {
        return StatusSemantic::FeedsHealthy;
    };
    let model_ok = state.check_model_available().is_ok()
        && state
            .market
            .as_ref()
            .is_some_and(|market| market.degraded.is_none())
        && state
            .system_health
            .as_ref()
            .is_some_and(|health| fresh_feed(&health.model, now_ns))
        && last_decision_current;
    if !model_ok {
        return StatusSemantic::FeedsHealthy;
    }
    let execution_ok = state.position_confirmed
        && state.system_health.as_ref().is_some_and(|health| {
            [&health.private, &health.account]
                .into_iter()
                .all(|feed| fresh_feed(feed, now_ns))
        })
        && fresh_authority(state, "/fapi/v1/exchangeInfo", now_ns)
        && state.requests.budget.ready
        && state.check_risk(now_ns).is_ok()
        && (record.plan.commands.is_empty()
            || state
                .check_decision_plan_now(&record.plan, now_ns, record.review_ns)
                .is_ok())
        && safety.healthy(state.config.contract.identity.rules_version)
        && safety.armed();
    if !execution_ok {
        return StatusSemantic::ModelSupported;
    }
    if state.config.mandate.operating.is_some()
        && state.economic_control_ready(now_ns)
        && record.certificate.as_ref().is_some_and(|certificate| {
            certificate.risk_increasing && now_ns < certificate.expires_ns
        })
        && state.halted.is_empty()
    {
        StatusSemantic::SafeToAddRisk
    } else {
        StatusSemantic::ExecutionAuthorized
    }
}

/// The last decision in brief.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecisionSummary {
    pub sequence: u64,
    pub now_ns: u64,
    pub review_ns: u64,
    pub choice: String,
    pub prepared_commands: usize,
    pub eligibility: Option<[crate::control::quote::Eligibility;2]>,
    pub target_lots: Option<[i64;2]>,
    pub deferred: Option<[Option<String>;2]>,
    pub current: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RetainedFacts {
    pub orders: usize,
    pub commands: usize,
    pub terminal_reports: usize,
    pub trades: usize,
    pub cash_events: usize,
    pub capital_events: usize,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatingPhase {
    #[default]
    Observation,
    Operating,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub phase: OperatingPhase,
    pub execution_quality: crate::engine::realized::Quality,
    pub online_evaluation: Option<crate::control::evaluation::Report>,
    pub public_fair: Result<crate::control::fair::Fair>,
    pub placement_evidence: Option<bool>,
    /// Post, Cancel, Amend and completed residence intervals.
    pub execution_observations: Option<[u64;4]>,
    pub model_sha256: Option<String>,
    pub model_epoch: u64,
    pub model_fault: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub model_unavailable: Option<String>,
    pub model_outages: u64,
    pub market_degraded: Option<String>,
    pub market_trades: Option<u64>,
    pub control_sha256: Option<String>,
    pub control_valid_until_ns: Option<u64>,
    pub control_continuation_evidence_sha256: Option<String>,
    pub authority_faults: std::collections::BTreeMap<String, String>,
    pub authority_sources: std::collections::BTreeMap<String, crate::input::AuthorityObservation>,
    pub missing_public_sources: Vec<String>,
    pub missing_authority_sources: Vec<String>,
    pub public_sources: std::collections::BTreeMap<String, crate::input::PublicCursor>,
    pub funding_forecast: Option<crate::facts::FundingForecast>,
    pub official_mark: Option<crate::facts::OfficialMark>,
    pub sequence: u64,
    pub clock_ns: u64,
    pub identity: crate::joint::controller::Identity,
    pub position: i64,
    pub equivalent_cash: i128,
    pub marked_wealth: Option<i128>,
    pub missing_fees: usize,
    #[serde(deserialize_with = "Option::deserialize")]
    pub retained_facts: Option<RetainedFacts>,
    pub active_orders: usize,
    pub pending_commands: usize,
    pub unknown_commands: usize,
    pub book_epoch: u64,
    pub book_sequence: u64,
    pub book_valid: bool,
    pub public_age_ns: u64,
    pub health_remaining_ns: Option<u64>,
    pub deadman_armed: bool,
    pub consumed_loss: i128,
    pub recovery_issues: Vec<String>,
    pub halt_reasons: Vec<String>,
    pub last_decision: Option<DecisionSummary>,
    /// 运行语义分级：ProcessAlive ≠ FeedsHealthy ≠ ModelSupported ≠
    /// ExecutionAuthorized ≠ SafeToAddRisk。
    pub semantic: StatusSemantic,
    pub feed_blocker: Option<String>,
    /// 快照发布时的单调时间（ns），用于判断数据是否过期。
    pub snapshot_ns: u64,
    /// 快照相对于 now_ns 的延迟（ms），None 表示无法计算。
    pub stale_ms: Option<u64>,
}
pub fn snapshot(state: &State, now_ns: u64) -> Result<Status> {
    if now_ns < state.clock_ns {
        return Err("status clock regression".into());
    }
    let mut safety = state.safety.clone();
    safety.tick(now_ns / 1_000_000)?;
    let marked_wealth = state
        .official_mark
        .as_ref()
        .map(|m| {
            state
                .ledger
                .risk_wealth(m.price_atoms, state.config.contract.money_decimals)
        })
        .transpose()?;
    let last_decision = state
        .last_decision
        .as_ref()
        .map(|record| {
            Ok::<_, String>(DecisionSummary {
                sequence: record.sequence,
                now_ns: record.decision.now_ns,
                review_ns: record.review_ns,
                choice: match &record.decision.choice {
                    Choice::Quote { .. } => "continuous_quote".into(),
                    Choice::Cancel { .. } => "protective_cancel".into(),
                    Choice::Unknown(reason) => format!("unknown: {reason}"),
                },
                prepared_commands: record.plan.commands.len(),
                eligibility: record.decision.target.as_ref().map(|t|t.eligibility),
                target_lots: record.decision.target.as_ref().map(|t|t.size_lots),
                deferred: record.decision.target.as_ref().map(|t|t.deferred.clone()),
                current: decision_current(state, record, now_ns)?,
            })
        })
        .transpose()?;
    let semantic = evaluate_semantic_at(
        state, now_ns, &safety, last_decision.as_ref().is_some_and(|record| record.current),
    );
    let phase = match semantic {
        StatusSemantic::SafeToAddRisk => OperatingPhase::Operating,
        _ => OperatingPhase::Observation,
    };
    Ok(Status {
        phase,
        execution_quality: state.quality(),
        online_evaluation: state.market.as_ref().map(|m|m.evaluation.report()),
        public_fair: state.public_fair_at(now_ns),
        placement_evidence: state.model.as_ref().map(|m|m.placement_evidence()),
        execution_observations: state.model.as_ref().and_then(|m|{
            let [post,cancel,amend]=m.execution.confirmation_latency.as_ref()?.basis.map(|b|b.own_samples);
            Some([post,cancel,amend,m.execution.evidence.tracked_orders])
        }),
        model_sha256: state.model.as_ref().map(|model| model.sha256()).transpose()?,
        model_epoch: state.model_epoch,
        model_fault: state.model_fault.clone(),
        model_unavailable: state
            .model_unavailable
            .clone()
            .or_else(|| state.model.is_none().then(|| "model_missing".into())),
        model_outages: state.model_outages,
        market_degraded: state.market.as_ref().and_then(|market| market.degraded.clone()),
        market_trades: state.market.as_ref().map(|market| market.trades),
        control_sha256: state.control.as_ref().map(|control| control.sha256()).transpose()?,
        control_valid_until_ns: state.control.as_ref().map(|control| control.valid_until_ns),
        control_continuation_evidence_sha256: state.control.as_ref()
            .filter(|control| control.covers(now_ns))
            .map(|control| control.continuation.evidence_sha256.clone()),
        authority_faults: state.authority_faults.clone(),
        authority_sources: state.authority_sources.clone(),
        missing_public_sources: [
            "public/depth",
            "public/aggTrade",
            "public/bookTicker",
            "public/markPrice",
        ]
        .into_iter()
        .filter(|source| !state.public_sources.contains_key(*source))
        .map(str::to_owned)
        .collect(),
        missing_authority_sources: ["/fapi/v1/exchangeInfo", "/fapi/v1/time"]
            .into_iter()
            .filter(|source| !state.authority_sources.contains_key(*source))
            .map(str::to_owned)
            .collect(),
        public_sources: state.public_sources.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        funding_forecast: state.funding_forecast.clone(),
        official_mark: state.official_mark.clone(),
        sequence: state.sequence,
        clock_ns: state.clock_ns,
        identity: state.config.contract.identity.clone(),
        position: state.ledger.position,
        equivalent_cash: state.ledger.cash_product_atoms,
        marked_wealth,
        missing_fees: state.ledger.missing_fees(),
        retained_facts: Some(RetainedFacts {
            orders: state.orders.len(),
            commands: state.commands.len(),
            terminal_reports: state.terminal_report_count(),
            trades: state.ledger.trade_count(),
            cash_events: state.ledger.cash_event_count(),
            capital_events: state.ledger.capital_event_count(),
        }),
        active_orders: state.active_orders().len(),
        pending_commands: state.pending_commands().count(),
        unknown_commands: state
            .outstanding_attempts()
            .filter(|(_, intent)| intent.status == CommandStatus::Unknown)
            .count(),
        book_epoch: state.book.epoch,
        book_sequence: state.book.sequence,
        book_valid: state.book.invalid.is_none()
            && state
                .public_sources
                .get("public/depth")
                .is_none_or(|cursor| cursor.gap.is_none()),
        public_age_ns: now_ns.saturating_sub(state.book.receive_ns),
        health_remaining_ns: state
            .health
            .as_ref()
            .map(|h| h.valid_until_ns.saturating_sub(now_ns)),
        deadman_armed: safety.armed(),
        consumed_loss: safety.consumed_loss,
        recovery_issues: state.recovery.as_ref().map_or_else(
            || vec!["reconciliation_required".into()],
            |r| r.issues.clone(),
        ),
        halt_reasons: state.halted.iter().cloned().collect(),
        last_decision,
        semantic,
        feed_blocker: feed_blocker(state, now_ns).map(str::to_owned),
        snapshot_ns: now_ns,
        stale_ms: None,
    })
}
