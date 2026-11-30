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
    /// 最近决策的计划通过 preview_plan。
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
        && state.decision_basis_sha256(record.decision.identification, now_ns)
            .is_ok_and(|basis| basis == record.decision.basis_sha256)
        && record.decision.now_ns <= now_ns
        && now_ns < record.review_ns
        && record.execution_signature == state.execution_signature()?)
}

fn evaluate_semantic_at(state: &State, now_ns: u64) -> StatusSemantic {
    if now_ns < state.clock_ns || state.halted.contains(crate::engine::SHUTDOWN_HALT) {
        return StatusSemantic::ProcessAlive;
    }
    let feeds_ok = state.system_health.as_ref().is_some_and(|health| {
        [&health.book, &health.trade, &health.reference]
            .into_iter()
            .all(|feed| fresh_feed(feed, now_ns))
    }) && [
        "public/depth",
        "public/aggTrade",
        "public/bookTicker",
        "public/markPrice",
    ]
    .into_iter()
    .all(|source| {
        state
            .public_sources
            .get(source)
            .is_some_and(|cursor| cursor.last_receive_ns <= now_ns && !cursor.identified_gap())
    }) && state.book.invalid.is_none()
        && state.model.as_ref().is_none_or(|model| {
            !model.market.features.contains(&crate::control::model::MarketFeature::ReferenceImbalance)
                || state.reference_imbalance(now_ns, model.support.maximum_market_age_ns).is_some()
        })
        && state
            .public_sources
            .get("public/depth")
            .is_some_and(|cursor| cursor.gap.is_none())
        && fresh_authority(state, "/fapi/v1/time", now_ns);
    if !feeds_ok {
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
        && decision_current(state, record, now_ns).unwrap_or(false);
    if !model_ok {
        return StatusSemantic::FeedsHealthy;
    }
    let mut safety = state.safety.clone();
    let execution_ok = record.send_authorized
        && state.position_confirmed
        && state.system_health.as_ref().is_some_and(|health| {
            [&health.private, &health.account]
                .into_iter()
                .all(|feed| fresh_feed(feed, now_ns))
        })
        && fresh_authority(state, "/fapi/v1/exchangeInfo", now_ns)
        && state
            .config
            .contract
            .fee_schedule
            .as_ref()
            .is_some_and(|fee| fee.usable_at(now_ns / 1_000_000))
        && state.requests.budget.ready
        && state.check_risk(now_ns).is_ok()
        && (record.plan.commands.is_empty()
            || state
                .preview_plan(&record.plan, now_ns, record.review_ns)
                .is_ok())
        && safety.tick(now_ns / 1_000_000).is_ok()
        && safety.healthy(state.config.contract.identity.rules_version)
        && safety.armed()
        && safety.check_budget(&state.config.mandate).is_ok();
    if !execution_ok {
        return StatusSemantic::ModelSupported;
    }
    if !record.decision.identification
        && state.model.as_ref().is_some_and(|model| {
            model.execution.qualified_at(now_ns)
                && model.execution.qualification.as_ref().is_some_and(|proof| proof.current_command_evidence())
        })
        && state
        .control
        .as_ref()
        .is_some_and(|control| control.eligibility.allows_economic_action())
        && state.operating_risk_status(now_ns).refusal().is_none()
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
    pub chosen: Option<String>,
    pub candidates: usize,
    pub omissions: usize,
    pub send_authorized: bool,
    pub prepared_commands: usize,
    pub identification: bool,
    pub economic_qualification: crate::control::select::EconomicQualification,
    pub learner_refresh_requested: bool,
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
    Identification,
    Operating,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    #[serde(default)]
    pub phase: OperatingPhase,
    pub model_sha256: Option<String>,
    pub model_epoch: u64,
    pub model_fault: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub model_unavailable: Option<String>,
    pub model_outages: u64,
    pub market_degraded: Option<String>,
    pub market_trades: Option<u64>,
    pub execution_qualified: Option<bool>,
    pub execution_qualification_valid_until_ns: Option<u64>,
    pub control_sha256: Option<String>,
    pub control_valid_until_ns: Option<u64>,
    pub control_continuation_evidence_sha256: Option<String>,
    pub control_eligibility: Option<crate::control::snapshot::OperatingEligibility>,
    pub control_constraints: Option<crate::control::reward::OperatingConstraints>,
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
    #[serde(default)]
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
    pub consumed_experiment: i128,
    #[serde(default)]
    pub reserved_experiment: i128,
    #[serde(default)]
    pub identification_intervals_open: usize,
    #[serde(default)]
    pub identification_attribution_pending: bool,
    /// Current marked exit cost for the open interval, in product atoms.
    /// Unavailable when the mark or fee schedule is stale.
    #[serde(default)]
    pub identification_exit_reserve: Option<i128>,
    pub last_identification_comparison: Option<crate::safety::IdentificationComparison>,
    pub recovery_issues: Vec<String>,
    pub halt_reasons: Vec<String>,
    pub last_decision: Option<DecisionSummary>,
    /// 运行语义分级：ProcessAlive ≠ FeedsHealthy ≠ ModelSupported ≠
    /// ExecutionAuthorized ≠ SafeToAddRisk。
    pub semantic: StatusSemantic,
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
    let semantic = evaluate_semantic_at(state, now_ns);
    let last_decision = state
        .last_decision
        .as_ref()
        .map(|record| {
            Ok::<_, String>(DecisionSummary {
                sequence: record.sequence,
                now_ns: record.decision.now_ns,
                review_ns: record.review_ns,
                choice: match &record.decision.choice {
                    Choice::Baseline => "baseline".into(),
                    Choice::Candidate(_) => "candidate".into(),
                    Choice::Unknown(reason) => format!("unknown: {reason}"),
                },
                chosen: record
                    .decision
                    .chosen()
                    .map(|evaluated| evaluated.candidate.label.clone()),
                candidates: record.decision.candidate_count(),
                omissions: record.decision.omitted_count(),
                send_authorized: record.send_authorized,
                prepared_commands: record.plan.commands.len(),
                economic_qualification: record.decision.economic_qualification,
                learner_refresh_requested: record.decision.requests_learner_refresh(),
                identification: record
                    .certificate
                    .as_ref()
                    .is_some_and(|certificate| certificate.identification),
                current: decision_current(state, record, now_ns)?,
            })
        })
        .transpose()?;
    let phase = match semantic {
        StatusSemantic::SafeToAddRisk => OperatingPhase::Operating,
        StatusSemantic::ExecutionAuthorized if state.halted.is_empty()
            && state.last_decision.as_ref().is_some_and(|record| record.decision.identification
                && !matches!(record.decision.choice, Choice::Unknown(_))) => OperatingPhase::Identification,
        _ => OperatingPhase::Observation,
    };
    Ok(Status {
        phase,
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
        execution_qualified: state.model.as_ref().map(|model| {
            model.execution.qualified_at(now_ns)
                && model.execution.qualification.as_ref().is_some_and(|proof| proof.current_command_evidence())
        }),
        execution_qualification_valid_until_ns: state.model.as_ref()
            .and_then(|model| model.execution.qualification.as_ref())
            .filter(|proof| proof.current_command_evidence())
            .map(|proof| proof.valid_until_ns),
        control_sha256: state.control.as_ref().map(|control| control.sha256()).transpose()?,
        control_valid_until_ns: state.control.as_ref().map(|control| control.valid_until_ns),
        control_continuation_evidence_sha256: state.control.as_ref()
            .filter(|control| control.covers(now_ns))
            .map(|control| control.continuation.evidence_sha256.clone()),
        control_eligibility: state.control.as_ref().map(|control| control.eligibility),
        control_constraints: state.control.as_ref().map(|control| control.constraints.clone()),
        authority_faults: state.authority_faults.clone(),
        authority_sources: state.authority_sources.clone(),
        missing_public_sources: [
            "public/depth",
            "public/aggTrade",
            "public/bookTicker",
            "public/markPrice",
        ]
        .into_iter()
        .chain((state.config.contract.identity.reference_market.is_some())
            .then_some(crate::input::PublicStream::ReferenceBookTicker.source()))
        .filter(|source| !state.public_sources.contains_key(*source))
        .map(str::to_owned)
        .collect(),
        missing_authority_sources: ["/fapi/v1/exchangeInfo", "/fapi/v1/time"]
            .into_iter()
            .filter(|source| !state.authority_sources.contains_key(*source))
            .map(str::to_owned)
            .collect(),
        public_sources: state.public_sources.clone(),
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
        consumed_experiment: safety.consumed_experiment,
        reserved_experiment: safety.reservations.values().try_fold(0_i128, |sum, reservation|
            sum.checked_add(reservation.experiment).ok_or("experiment reserve total overflow"))?,
        identification_intervals_open: usize::from(!safety.identification_cycles.is_empty()),
        identification_attribution_pending: safety.interval_accounting && !safety.identification_cycles.is_empty()
            && safety.identification_start_wealth_18.is_none(),
        identification_exit_reserve: state.identification_exit_reserve(now_ns),
        last_identification_comparison: safety.last_identification_comparison.clone(),
        recovery_issues: state.recovery.as_ref().map_or_else(
            || vec!["reconciliation_required".into()],
            |r| r.issues.clone(),
        ),
        halt_reasons: state.halted.iter().cloned().collect(),
        last_decision,
        semantic,
        snapshot_ns: now_ns,
        stale_ms: None,
    })
}
