//! Inspectable deterministic core status; no remote metrics dependency.
use crate::{
    Result,
    engine::{CommandStatus, State},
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
    /// model_fault/model_unavailable 为空、continuous_state 存在、
    /// Readiness 的 observation/belief/value 就绪。
    ModelSupported,
    /// ModelSupported 成立、authorized 就绪、Maker 费率为零、
    /// 预算 ready、preview_plan 通过。
    ExecutionAuthorized,
    /// ExecutionAuthorized 成立、readiness_disposition 为 Ready、
    /// 无 halt、无清算中：可以正常新增做市风险。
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

// A stored assessment describes its original facts. Status must not present
// its conclusions as current after a fill, rule change, posterior update, or
// elapsed review deadline. Checking these identities performs no QVI solve.
fn assessment_current(
    state: &State,
    proposal: &crate::joint::qvi_runtime::Proposal,
    now_ns: u64,
) -> Result<bool> {
    use crate::joint::{controller::fingerprint, qvi_runtime::mode_signature};
    let Some(artifact) = &state.continuous else {
        return Ok(false);
    };
    let Some(information) = &state.continuous_state else {
        return Ok(false);
    };
    let certificate = &proposal.readiness;
    let artifact_hash = artifact.identity()?.0;
    let posterior_hash = match &state.continuous_joint {
        Some(posterior) => fingerprint(posterior)?,
        None => fingerprint(information)?,
    };
    let risk_increasing = proposal.plan.commands.iter().any(|command| {
        matches!(
            command.action,
            crate::joint::control::Action::Post { .. }
                | crate::joint::control::Action::Amend { .. }
        )
    });
    Ok(proposal.identity == artifact.model.identity
        && proposal.artifact_hash == artifact_hash
        && certificate.artifact_hash == artifact_hash
        && !certificate.value_hash.is_empty()
        && proposal.now_ns == certificate.checked_ns
        && proposal.now_ns <= now_ns
        && now_ns < proposal.expires_ns
        && proposal.expires_ns == artifact.expires_ns
        && certificate.expires_ns == proposal.expires_ns
        && proposal.decision.next_review.is_finite()
        && now_ns < artifact.model_deadline_ns(proposal.decision.next_review)?
        && certificate.risk_increasing == risk_increasing
        && certificate.posterior_hash == posterior_hash
        && certificate.fact_watermark_hash
            == fingerprint(&(
                &state.source_sequences,
                &state.public_sources,
                &state.continuous_sources,
            ))?
        && certificate.execution_hash == mode_signature(state)?
        && certificate.resource_hash
            == fingerprint(&(
                &state.continuous_resources,
                state.safety.consumed_loss,
                state.safety.consumed_experiment,
                state.ledger.position,
                state.ledger.cash_product_atoms,
            ))?
        && certificate.candidate_hash == fingerprint(&(&proposal.decision.choice, &proposal.plan))?
        && certificate.terminal_hash
            == fingerprint(&(&artifact_hash, artifact.value_terminal_time()?))?
        && certificate.authorization_hash
            == fingerprint(&(
                &state.config.contract,
                &state.config.mandate,
                state.health.as_ref().map(|h| h.facts_version),
                state.requests.budget.version,
            ))?)
}

/// Evaluate at the canonical clock for existing callers. Published snapshots
/// use their actual publication clock below, so quiet/stalled streams expire.
pub fn evaluate_semantic(state: &State) -> StatusSemantic {
    evaluate_semantic_at(state, state.clock_ns)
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
        && state
            .public_sources
            .get("public/depth")
            .is_some_and(|cursor| cursor.gap.is_none())
        && fresh_authority(state, "/fapi/v1/time", now_ns);
    if !feeds_ok {
        return StatusSemantic::ProcessAlive;
    }
    let Some(proposal) = &state.last_action_assessment else {
        return StatusSemantic::FeedsHealthy;
    };
    let model_ok = state.check_model_available().is_ok()
        && state.continuous_joint.is_some()
        && state
            .system_health
            .as_ref()
            .is_some_and(|health| fresh_feed(&health.model, now_ns))
        && assessment_current(state, proposal, now_ns).unwrap_or(false)
        && proposal.readiness.observation.ready()
        && proposal.readiness.belief.ready()
        && proposal.readiness.value.ready();
    if !model_ok {
        return StatusSemantic::FeedsHealthy;
    }
    let mut safety = state.safety.clone();
    let execution_ok = proposal.readiness.action.ready()
        && proposal.readiness.authorized.ready()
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
            .is_some_and(|fee| fee.maker_fee_millibp == 0 && fee.usable_at(now_ns / 1_000_000))
        && state.requests.budget.ready
        && state.check_risk(now_ns).is_ok()
        && state
            .preview_plan(&proposal.plan, now_ns, proposal.expires_ns)
            .is_ok()
        && safety.tick(now_ns / 1_000_000).is_ok()
        && safety.healthy(state.config.contract.identity.rules_version)
        && safety.armed()
        && safety.check_budget(&state.config.mandate).is_ok();
    if !execution_ok {
        return StatusSemantic::ModelSupported;
    }
    if proposal.readiness.risk_increasing
        && proposal.readiness_disposition()
            == crate::joint::qvi_runtime::ReadinessDisposition::Ready
        && state.halted.is_empty()
    {
        StatusSemantic::SafeToAddRisk
    } else {
        StatusSemantic::ExecutionAuthorized
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    pub model_version: Option<u64>,
    pub calibration_version: Option<String>,
    pub model_fault: Option<String>,
    #[serde(default)]
    pub model_unavailable: Option<String>,
    #[serde(default)]
    pub model_outages: u64,
    pub unknown_model_errors: Vec<String>,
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
    pub recovery_issues: Vec<String>,
    pub halt_reasons: Vec<String>,
    pub continuous_model_hash: Option<String>,
    pub continuous_time: Option<f64>,
    pub risk_resources: Vec<f64>,
    pub supported_value_nodes: Option<usize>,
    pub last_action_readiness: Option<crate::joint::qvi_runtime::ReadinessCertificate>,
    /// Historical report at last_action_readiness.checked_ns, not a renewed
    /// certificate for this status snapshot's clock or current account state.
    #[serde(deserialize_with = "crate::joint::qvi::required_report_option")]
    pub last_decision_error_report: Option<crate::joint::qvi::DecisionErrorReport>,
    pub readiness_disposition: Option<crate::joint::qvi_runtime::ReadinessDisposition>,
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
    Ok(Status {
        model_version: state
            .continuous
            .as_ref()
            .map(|a| a.model.identity.model_version),
        calibration_version: state
            .continuous
            .as_ref()
            .map(|a| a.model.calibration_version.clone()),
        model_fault: state.model_fault.clone(),
        model_unavailable: state
            .model_unavailable
            .clone()
            .or_else(|| state.continuous.is_none().then(|| "model_missing".into())),
        model_outages: state.model_outages,
        unknown_model_errors: state.continuous.as_ref().map_or_else(
            || vec!["model_missing".into()],
            |a| {
                a.unknown_value_errors()
                    .into_iter()
                    .map(str::to_owned)
                    .collect()
            },
        ),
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
        active_orders: state.orders.values().filter(|o| !o.order.terminal).count(),
        pending_commands: state
            .commands
            .values()
            .filter(|c| {
                matches!(
                    c.status,
                    CommandStatus::Waiting
                        | CommandStatus::Prepared
                        | CommandStatus::Attempted
                        | CommandStatus::Unknown
                )
            })
            .count(),
        unknown_commands: state
            .commands
            .values()
            .filter(|c| c.status == CommandStatus::Unknown)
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
        recovery_issues: state.recovery.as_ref().map_or_else(
            || vec!["reconciliation_required".into()],
            |r| r.issues.clone(),
        ),
        halt_reasons: state.halted.iter().cloned().collect(),
        continuous_model_hash: state
            .continuous
            .as_ref()
            .map(|a| a.value_model_version())
            .transpose()?,
        continuous_time: state.continuous_time,
        risk_resources: state.continuous_resources.clone(),
        supported_value_nodes: state.continuous.as_ref().and_then(|artifact| {
            match &artifact.value {
                crate::joint::qvi_runtime::ValueRepresentation::Dense(value) => {
                    value.slices.last().map(|slice| {
                        slice
                            .supported
                            .iter()
                            .filter(|supported| **supported)
                            .count()
                    })
                }
                crate::joint::qvi_runtime::ValueRepresentation::Joint => artifact
                    .joint
                    .as_ref()
                    .and_then(|joint| joint.continuation.as_ref())
                    .map(|continuation| continuation.full.nodes().len()),
            }
        }),
        last_action_readiness: state
            .last_action_assessment
            .as_ref()
            .map(|proposal| proposal.readiness.clone()),
        last_decision_error_report: state
            .last_action_assessment
            .as_ref()
            .map(|proposal| proposal.decision.error_report.clone()),
        readiness_disposition: state.last_action_assessment.as_ref().and_then(|proposal| {
            if !assessment_current(state, proposal, now_ns).unwrap_or(false) {
                return None;
            }
            let disposition = proposal.readiness_disposition();
            if matches!(
                disposition,
                crate::joint::qvi_runtime::ReadinessDisposition::Ready
                    | crate::joint::qvi_runtime::ReadinessDisposition::EconomicWait
            ) && semantic.level() < StatusSemantic::ExecutionAuthorized.level()
            {
                None
            } else {
                Some(disposition)
            }
        }),
        semantic,
        snapshot_ns: now_ns,
        stale_ms: None,
    })
}

#[cfg(test)]
mod safety_invariants {
    use super::*;
    use crate::{
        health::{FeedHealth, FeedStatus, SystemHealth},
        input::PublicCursor,
    };
    const NOW: u64 = 1_000_000;
    const UNTIL: u64 = 3_000_000;

    fn state() -> State {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        State::new(serde_json::from_value(fixture["core"].clone()).unwrap()).unwrap()
    }

    fn feeds() -> State {
        let mut state = state();
        let feed = FeedHealth {
            status: FeedStatus::Healthy,
            reason: None,
            last_receive_ns: Some(NOW),
            valid_until_ns: Some(UNTIL),
        };
        state.system_health = Some(SystemHealth {
            book: feed.clone(),
            trade: feed.clone(),
            reference: feed.clone(),
            model: feed,
            private: FeedHealth::missing(),
            account: FeedHealth::missing(),
        });
        for source in [
            "public/depth",
            "public/aggTrade",
            "public/bookTicker",
            "public/markPrice",
        ] {
            state.public_sources.insert(
                source.into(),
                PublicCursor {
                    epoch: 1,
                    last_receive_ns: NOW,
                    ..Default::default()
                },
            );
        }
        state.book.invalid = None;
        state.authority_sources.insert(
            "/fapi/v1/time".into(),
            crate::input::AuthorityObservation {
                endpoint: "/fapi/v1/time".into(),
                evidence_hash: "a".repeat(64),
                contract_sha256: crate::joint::controller::fingerprint(&state.config.contract)
                    .unwrap(),
                receive_ns: NOW,
                wall_time_ns: Some(1_000_000_000),
                valid_until_ns: Some(UNTIL),
                clock_offset_ms: Some((0, 0)),
                accounting_time_policy: None,
                rate_limits: Default::default(),
            },
        );
        state
    }

    #[test]
    fn missing_model_is_explicit_without_mutating_core_state() {
        let state = state();
        assert!(state.model_unavailable.is_none());
        let status = snapshot(&state, NOW).unwrap();
        assert_eq!(status.model_unavailable.as_deref(), Some("model_missing"));
        assert!(
            status
                .unknown_model_errors
                .iter()
                .any(|reason| reason == "model_missing")
        );
        assert_eq!(status.semantic, StatusSemantic::ProcessAlive);
        assert!(state.model_unavailable.is_none());
    }

    #[test]
    fn publication_time_expires_feeds_and_authority_without_another_event() {
        let state = feeds();
        assert_eq!(
            snapshot(&state, NOW).unwrap().semantic,
            StatusSemantic::FeedsHealthy
        );
        assert_eq!(
            snapshot(&state, UNTIL).unwrap().semantic,
            StatusSemantic::ProcessAlive
        );
        for invalid in 0..5 {
            let mut stale = state.clone();
            match invalid {
                0 => stale.system_health.as_mut().unwrap().book.valid_until_ns = None,
                1 => {
                    stale
                        .system_health
                        .as_mut()
                        .unwrap()
                        .reference
                        .last_receive_ns = Some(NOW + 1)
                }
                2 => {
                    stale
                        .authority_sources
                        .get_mut("/fapi/v1/time")
                        .unwrap()
                        .valid_until_ns = Some(NOW)
                }
                3 => {
                    stale.authority_sources.remove("/fapi/v1/time");
                }
                4 => {
                    stale
                        .public_sources
                        .get_mut("public/markPrice")
                        .unwrap()
                        .gap = Some(crate::input::PublicGap::ConnectionChanged)
                }
                _ => unreachable!(),
            }
            assert_eq!(
                snapshot(&stale, NOW).unwrap().semantic,
                StatusSemantic::ProcessAlive,
                "case {invalid}"
            );
        }
    }

    // Fixed certificate identity checks only. Ready labels here do not supply
    // missing account/safety evidence and never authorize any real command.
    fn assessed() -> State {
        use crate::joint::{
            controller::fingerprint,
            qvi,
            qvi_runtime::{Proposal, ReadinessCertificate, ReadinessConclusion, mode_signature},
        };
        let mut state = feeds();
        let (mut artifact, posterior) =
            crate::joint::qvi_runtime::runtime_invariants::terminal_fixture();
        artifact.model.identity = state.config.contract.identity.clone();
        state.continuous_state = Some(qvi::State {
            mode: 0,
            coordinates: vec![0.0],
        });
        state.continuous_joint = Some(posterior);
        state.continuous = Some(std::sync::Arc::new(artifact));
        let artifact = state.continuous.as_ref().unwrap();
        let artifact_hash = artifact.identity().unwrap().0;
        let plan = crate::joint::control::Plan { commands: vec![] };
        let choice = qvi::Choice::Wait("wait".into());
        let readiness = ReadinessCertificate {
            artifact_hash: artifact_hash.clone(),
            value_hash: "fixed-value-identity".into(),
            posterior_hash: fingerprint(state.continuous_joint.as_ref().unwrap()).unwrap(),
            fact_watermark_hash: fingerprint(&(
                &state.source_sequences,
                &state.public_sources,
                &state.continuous_sources,
            ))
            .unwrap(),
            execution_hash: mode_signature(&state).unwrap(),
            resource_hash: fingerprint(&(
                &state.continuous_resources,
                state.safety.consumed_loss,
                state.safety.consumed_experiment,
                state.ledger.position,
                state.ledger.cash_product_atoms,
            ))
            .unwrap(),
            candidate_hash: fingerprint(&(&choice, &plan)).unwrap(),
            terminal_hash: fingerprint(&(&artifact_hash, artifact.value_terminal_time().unwrap()))
                .unwrap(),
            authorization_hash: fingerprint(&(
                &state.config.contract,
                &state.config.mandate,
                state.health.as_ref().map(|h| h.facts_version),
                state.requests.budget.version,
            ))
            .unwrap(),
            checked_ns: NOW,
            expires_ns: artifact.expires_ns,
            risk_increasing: false,
            observation: ReadinessConclusion::Ready,
            belief: ReadinessConclusion::Ready,
            value: ReadinessConclusion::Ready,
            action: ReadinessConclusion::Ready,
            authorized: ReadinessConclusion::Ready,
        };
        state.last_action_assessment = Some(Proposal {
            replay_version: crate::joint::qvi_runtime::PROPOSAL_REPLAY_VERSION,
            identity: artifact.model.identity.clone(),
            artifact_hash,
            engine_sequence: state.sequence,
            information_sequence: state.sequence,
            account_version: 0,
            now_ns: NOW,
            expires_ns: artifact.expires_ns,
            plan,
            readiness,
            decision: qvi::Decision {
                time: NOW as f64 / 1e9,
                state: state.continuous_state.clone().unwrap(),
                choice,
                value: 0.0,
                continuation_value: 0.0,
                next_review: UNTIL as f64 / 1e9,
                advantage: None,
                epsilon_a: None,
                error_report: qvi::DecisionErrorReport::from_bounds(
                    qvi::DecisionContinuation::JointGated,
                    vec![],
                    None,
                    None,
                    vec!["status invariant fixture supplies no action bounds".into()],
                )
                .unwrap(),
                residual: None,
                unidentified: false,
            },
        });
        state
    }

    #[test]
    fn historical_readiness_cannot_outlive_facts_resources_or_review_deadline() {
        let state = assessed();
        let reported = snapshot(&state, NOW).unwrap();
        let error_report = reported.last_decision_error_report.unwrap();
        assert_eq!(
            error_report,
            state
                .last_action_assessment
                .as_ref()
                .unwrap()
                .decision
                .error_report
        );
        assert!(error_report.scope_gap.is_none());
        assert!(
            assessment_current(&state, state.last_action_assessment.as_ref().unwrap(), NOW)
                .unwrap()
        );
        for changed in 0..4 {
            let mut next = state.clone();
            match changed {
                0 => {
                    next.source_sequences
                        .insert("private/fill".into(), (1, "b".repeat(64)));
                }
                1 => next.ledger.cash_product_atoms += 1,
                2 => next.requests.budget.version += 1,
                3 => next.continuous_joint.as_mut().unwrap().time += 0.001,
                _ => unreachable!(),
            }
            assert!(
                !assessment_current(&next, next.last_action_assessment.as_ref().unwrap(), NOW)
                    .unwrap()
            );
            assert!(
                snapshot(&next, NOW)
                    .unwrap()
                    .readiness_disposition
                    .is_none()
            );
        }
        let proposal = state.last_action_assessment.as_ref().unwrap();
        let review_ns = state
            .continuous
            .as_ref()
            .unwrap()
            .model_deadline_ns(proposal.decision.next_review)
            .unwrap();
        assert!(!assessment_current(&state, proposal, review_ns).unwrap());
    }

    #[test]
    fn ready_labels_do_not_replace_current_account_and_protection_evidence() {
        let mut state = assessed();
        state.requests.budget.ready = true;
        // The previous implementation promoted these labels and a ready
        // request budget despite absent account facts and deadman protection.
        let status = snapshot(&state, NOW).unwrap();
        assert_eq!(status.semantic, StatusSemantic::ModelSupported);
        assert!(status.readiness_disposition.is_none());
        assert!(status.last_action_readiness.unwrap().authorized.ready());
        assert!(!status.deadman_armed);
    }
}
