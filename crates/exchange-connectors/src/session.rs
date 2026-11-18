//! Atomic adapter-to-core ingest and one-step scheduler integration. Model work
//! is returned to the shared controller; the adapter never invents proposals.
use crate::{
    Result,
    auth::Credentials,
    execution::{Binding, DispatchOptions},
    market::MarketAdapter,
    private::{self, FillRegistry},
    rest::Client,
};
use mm_core::{
    contracts::{self, ModelRecovery, ModelRelease, SupportDomain},
    engine::{CommandStatus, Engine, Event, Receipt, ReceiptOutcome, Work},
    handoff::{MonotonicClock, Outcome},
    input::Frame,
    joint::control::Action,
    observation,
    orders::Pending,
};
use serde::{Deserialize, Serialize};
use std::{cell::RefCell, collections::BTreeMap};
#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub binding: Binding,
    #[serde(default)]
    last_private_transport_ns: u64,
    #[serde(default)]
    last_public_transport_ns: u64,
    #[serde(default)]
    last_public_connection: Option<u32>,
    private_epoch: u64,
    last_private_connection: Option<u32>,
    market: MarketAdapter,
    fills: FillRegistry,
    #[serde(default)]
    model: Option<ModelIngress>,
    /// Set only by the dedicated daemon entry point, never by service JSON.
    #[serde(skip)]
    decision_shadow: bool,
    /// Latest no-send proposal, consumed by the bounded diagnostic logger.
    #[serde(skip)]
    shadow_proposal: RefCell<Option<mm_core::joint::qvi_runtime::Proposal>>,
    /// Kernel time of the last Shadow attempt to reactivate retained
    /// statistics (`observe_model`).
    reactivation_attempt_ns: std::cell::Cell<u64>,
    /// Decisions that ended in ComputeDeadline (no proposal, no new risk).
    compute_deadlines: std::cell::Cell<u64>,
    /// Decision evaluations attempted, and those that produced a proposal.
    decisions: std::cell::Cell<u64>,
    proposals: std::cell::Cell<u64>,
    /// Let the kernel refresh derived health from each public frame, so
    /// `HealthSystem` is logged only when the derivation here differs.
    #[serde(skip, default = "enabled")]
    pub(crate) kernel_health: bool,
    /// The previous run stopped cleanly: a complete reconciliation also
    /// clears the `shutdown_requested` halt it left. Set at startup only,
    /// and dropped when this run's own shutdown begins.
    #[serde(skip)]
    clear_shutdown_on_reconcile: bool,
    /// Whether a complete reconciliation also clears the server clock halt
    /// (`clock_check::SERVER_CLOCK_HALT`). Off by default; the driver turns
    /// it on only in a run that measured the clock in bounds at its start
    /// and has not latched the halt itself.
    #[serde(skip)]
    clear_clock_halt_on_reconcile: bool,
    /// The bound fee schedule expired during this run
    /// (`expire_fee_schedule`): no quote is decided again until a restart.
    #[serde(skip)]
    fee_schedule_expired: Option<String>,
    /// Offline training export only (`training_export`): records the
    /// signature and content of every committed batch. Read-only: it never
    /// changes what is applied or decided.
    #[cfg(feature = "offline-tools")]
    #[serde(skip)]
    tap: Option<ObservationTap>,
}
/// Signature and content of each batch the session committed, in order, as
/// the model would have been handed them (audit A2). The schema is the one
/// a release declares; a missing schema cannot become a fact-kind signature.
#[cfg(feature = "offline-tools")]
#[derive(Clone, Debug)]
pub struct ObservationTap {
    pub schema: mm_core::observation::Schema,
    pub batches: Vec<TappedBatch>,
}
#[cfg(feature = "offline-tools")]
#[derive(Clone, Debug)]
pub struct TappedBatch {
    /// The actual canonical packet that produced this observation. Training
    /// must retain its source/receive/coverage identity alongside the features.
    pub frame: mm_core::input::Frame,
    pub training_exclusion: Option<String>,
    pub signature: String,
    /// None when the batch content could not be quantized.
    pub content: Option<mm_core::observation::Content>,
    pub apply_ns: u64,
    pub causal_gap: Option<String>,
}
/// Halt of a Binance MARGIN_CALL. Not cleared by reconciliation.
pub const MARGIN_CALL_HALT: &str = "margin_call";
/// The venue closed (part of) the position by auto-deleveraging this
/// account as the profitable counterparty of a bankrupt position: settled
/// at that position's bankruptcy price, possibly outside the normal market
/// range (#58). Never an own decision; the position and cash changed
/// outside the kernel.
pub const ADL_EXECUTION_HALT: &str = "adl_execution";
/// The venue liquidated (part of) this account's position.
pub const LIQUIDATION_EXECUTION_HALT: &str = "liquidation_execution";
/// The venue settled the position at delivery or delisting.
pub const SETTLEMENT_EXECUTION_HALT: &str = "settlement_execution";
/// The forced close a venue client id names (Binance documents the
/// `adl_autoclose`, `autoclose-` and `settlement_autoclose-` prefixes).
pub fn forced_close_halt(client_id: &str) -> Option<&'static str> {
    if client_id.starts_with("adl_autoclose") {
        Some(ADL_EXECUTION_HALT)
    } else if client_id.starts_with("settlement_autoclose-") {
        Some(SETTLEMENT_EXECUTION_HALT)
    } else if client_id.starts_with("autoclose-") {
        Some(LIQUIDATION_EXECUTION_HALT)
    } else {
        None
    }
}
/// Halt of a Binance ACCOUNT_CONFIG_UPDATE: account modes unproven.
pub const ACCOUNT_MODE_HALT: &str = "account_mode_unproven";
/// Halt of a Binance ALGO_UPDATE, STRATEGY_UPDATE, GRID_UPDATE or
/// CONDITIONAL_ORDER_TRIGGER_REJECT: orders this system never places, which
/// the open-order reads cannot see. Not cleared by reconciliation.
pub const EXTERNAL_ALGO_HALT: &str = "external_algo_order";
/// Private source of Binance ACCOUNT_CONFIG_UPDATE frames.
pub const ACCOUNT_CONFIG_SOURCE: &str = "private/ACCOUNT_CONFIG_UPDATE";
fn enabled() -> bool {
    true
}

#[derive(Clone, Serialize, Deserialize)]
struct ModelIngress {
    initial: mm_core::joint::qvi::State,
    prior_evidence_hash: String,
    support: SupportDomain,
    batch_labels: BTreeMap<String, Option<String>>,
    initial_flow: String,
    maximum_market_age_ns: u64,
    #[serde(default)]
    recovery: Option<ModelRecovery>,
    observation_schema: mm_core::observation::Schema,
}
/// Positive queried fills have a reconciliation likelihood. Other query
/// results need a coverage/status contract before they can condition belief.
fn history_fill_observation(facts: &[mm_core::input::Fact]) -> bool {
    !facts.is_empty()
        && facts
            .iter()
            .all(|fact| matches!(fact, mm_core::input::Fact::Fill { .. }))
}
/// A positive immutable terminal is query evidence. Nonterminal snapshots
/// and empty pages do not establish absence of unseen execution.
fn terminal_query_observation(
    state: &mm_core::engine::State,
    facts: &[mm_core::input::Fact],
) -> bool {
    !facts.is_empty()
        && facts.iter().all(|fact| match fact {
            mm_core::input::Fact::Fill { .. } => true,
            mm_core::input::Fact::OrderTerminal { order, .. } => {
                state.orders.get(&order.id).is_some_and(|managed| {
                    managed.reduce_only && managed.generation == order.generation
                })
            }
            _ => false,
        })
        && facts
            .iter()
            .any(|fact| matches!(fact, mm_core::input::Fact::OrderTerminal { .. }))
}
fn unsupported_query(state: &mm_core::engine::State, frame: &Frame) -> bool {
    match frame.source.as_str() {
        "private/order-query" => !terminal_query_observation(state, &frame.facts),
        "private/history" => {
            !history_fill_observation(&frame.facts)
                && !terminal_query_observation(state, &frame.facts)
        }
        _ => false,
    }
}

/// Audit the entire suffix before calling the survival/event filter. A fresh
/// snapshot or a cleared halt describes current health; neither fills an older
/// interval in which the source was not observed. The current recovery path
/// has no qualified observation law for those intervals.
fn recovery_history_problem(
    engine: &mut Engine,
    base_state_sequence: u64,
    joint_filter: bool,
) -> Result<Option<String>> {
    let mut problem = None;
    engine.visit_state_history_after(base_state_sequence, |sequence, before, event, after| {
        if problem.is_some() {
            return Ok(());
        }
        let source_problem = match event {
            Event::Restart => Some("process restart leaves an unobserved interval"),
            Event::ClockDiscontinuity { .. } => Some("physical observation clock is discontinuous"),
            Event::BookInvalid { .. } => {
                Some("public observation transport or book was interrupted")
            }
            Event::Trip { reason } | Event::TripReduce { reason }
                if matches!(
                    reason.as_str(),
                    "private_connection_lost"
                        | "private_stream_gap"
                        | "private_sequence_unanchored"
                        | "private_evidence_invalid"
                ) =>
            {
                Some("private observation history was interrupted")
            }
            _ if before.book.invalid.is_none() && after.book.invalid.is_some() => {
                Some("canonical depth continuity was lost")
            }
            _ if before
                .public_sources
                .values()
                .any(|source| source.identified_gap())
                || after
                    .public_sources
                    .values()
                    .any(|source| source.identified_gap()) =>
            {
                Some("public source history contains an identified gap")
            }
            _ if after.public_sources.iter().any(|(name, next)| {
                before.public_sources.get(name).is_some_and(|previous| {
                    previous.epoch != 0
                        && next.epoch != previous.epoch
                        && !(next.last.as_ref().is_some_and(|last| {
                            last.stream == mm_core::input::PublicStream::AggregateTrade
                        }) && previous
                            .native_sequence
                            .zip(next.native_sequence)
                            .is_some_and(|(old, new)| old.checked_add(1) == Some(new)))
                })
            }) =>
            {
                Some("public source epoch changed without complete observation continuity")
            }
            _ => None,
        };
        let frame = match event {
            Event::EvidenceApplied { frame, .. } | Event::EvidenceFrame(frame) => Some(frame),
            _ => None,
        };
        if frame.is_some_and(|frame| {
            unsupported_query(before, frame)
        }) {
            problem = Some(format!(
                "recovery event {sequence}: authoritative query lacks a complete joint query observation contract"
            ));
            return Ok(());
        }
        let frame_interrupted = frame.is_some_and(|frame| {
            frame
                .facts
                .iter()
                .any(|fact| matches!(fact, mm_core::input::Fact::BookInvalid(_)))
        });
        if let Some(reason) = source_problem.or(frame_interrupted
            .then_some("canonical frame records an interrupted public observation source"))
        {
            problem = Some(format!("recovery event {sequence}: {reason}"));
            return Ok(());
        }
        // Only canonical frames carry the batch and availability contract
        // this refilter implements. Giving an ignored direct event the current
        // watermark would silently turn its missing likelihood into silence.
        let direct_kind = match event {
            Event::FundingForecast(_) => Some("FundingForecast"),
            Event::OfficialMark(_) => Some("OfficialMark"),
            Event::ReferencePrice(_) => Some("ReferencePrice"),
            Event::PublicTrade(_) => Some("PublicTrade"),
            Event::HistoricalPublicTrade(_) => Some("HistoricalPublicTrade"),
            Event::Ticker(_) => Some("Ticker"),
            Event::BookSnapshot(_) => Some("BookSnapshot"),
            Event::BookDelta(_) => Some("BookDelta"),
            Event::Fill { .. } => Some("Fill"),
            Event::Cash { .. } => Some("Cash"),
            Event::Receipt(_) => Some("Receipt"),
            Event::OrderClosed { .. } => Some("OrderClosed"),
            _ => None,
        };
        if let Some(kind) = direct_kind {
            problem = Some(format!(
                "recovery event {sequence}: direct {kind} has no implemented canonical batch refilter"
            ));
            return Ok(());
        }
        if joint_filter && before.continuous.is_some() && let Some(frame) = frame
            && !frame.facts.iter().all(|fact| matches!(fact,
                mm_core::input::Fact::PublicObservation(_) |
                mm_core::input::Fact::AuthorityObservation(_)))
            && !matches!(event, Event::EvidenceApplied { joint: Some(_), .. })
        {
            problem = Some(format!("recovery event {sequence}: canonical observation lacks its durable joint input"));
        }
        Ok(())
    })?;
    Ok(problem)
}

impl Session {
    /// Create the Binance-to-Core session boundary. Model support belongs to
    /// the installed release and is validated when that release is configured.
    pub fn new(binding: Binding, engine: &Engine) -> Result<Self> {
        binding.check_state(engine.state())?;
        let identity = binding.contract.identity.clone();
        let mut market = MarketAdapter::new(
            binding.venue,
            identity.clone(),
            *binding.contract.units(),
            engine.state().config.maximum_book_levels,
        )?;
        market.seed_sources(engine.state())?;
        Ok(Self {
            binding,
            last_private_transport_ns: 0,
            last_public_transport_ns: 0,
            last_public_connection: None,
            private_epoch: engine
                .state()
                .source_epochs
                .iter()
                .filter(|(source, _)| source.starts_with("private/"))
                .map(|(_, epoch)| *epoch)
                .max()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or("private ingress epoch overflow")?,
            last_private_connection: None,
            market,
            fills: FillRegistry::default(),
            model: None,
            decision_shadow: false,
            shadow_proposal: RefCell::new(None),
            reactivation_attempt_ns: std::cell::Cell::new(0),
            compute_deadlines: std::cell::Cell::new(0),
            decisions: std::cell::Cell::new(0),
            proposals: std::cell::Cell::new(0),
            kernel_health: true,
            clear_shutdown_on_reconcile: false,
            clear_clock_halt_on_reconcile: false,
            fee_schedule_expired: None,
            #[cfg(feature = "offline-tools")]
            tap: None,
        })
    }
    pub(crate) fn enable_decision_shadow(&mut self) {
        self.decision_shadow = true;
    }
    pub(crate) fn take_shadow_proposal(&mut self) -> Option<mm_core::joint::qvi_runtime::Proposal> {
        self.shadow_proposal.borrow_mut().take()
    }
    /// Load only a precomputed release. No compile/fit/solve call is reachable here.
    pub fn configure_model(&mut self, engine: &mut Engine, release: ModelRelease) -> Result<()> {
        // Only daemon::run_shadow can enable decision_shadow, after the
        // process rejects private feeds, execution and control sockets.
        // Real always requires production admission; no-send Shadow can
        // inspect a structurally valid model with explicit Unknown errors.
        if self.decision_shadow {
            release.validate()?;
        } else {
            release.admit()?;
        }
        if release.artifact.contract_hash.as_ref()
            != Some(&mm_core::joint::controller::fingerprint(
                &engine.state().config.contract,
            )?)
        {
            return Err("release contract identity mismatch".into());
        }
        release
            .support
            .validate_release(&release.artifact, Some(&engine.state().config.contract))?;
        if let Some(active) = &engine.state().continuous
            && mm_core::joint::controller::fingerprint(active)? != release.artifact_hash
        {
            return Err("resume release differs from WAL model".into());
        }
        self.binding.bind_engine(engine)?;
        if engine.state().continuous.is_none() {
            engine.install_continuous(release.artifact, release.risk_resources)?;
        }
        self.model = Some(ModelIngress {
            initial: release.initial,
            prior_evidence_hash: release.prior_evidence_hash,
            support: release.support,
            batch_labels: release.batch_labels,
            initial_flow: release.initial_flow,
            maximum_market_age_ns: release.maximum_market_age_ns,
            recovery: release.recovery,
            observation_schema: release.observation_schema,
        });
        Ok(())
    }

    /// Replaces the running model by an admitted `release` (final design
    /// §7.6): the kernel refilters the recorded causal history with it
    /// (`Engine::replace_model_refiltered`) and activates model and
    /// posterior atomically, then this session reads the new release's
    /// observation law. Refused (nothing changes: model, posterior, orders,
    /// account, WAL) when the release is not admitted, belongs to another
    /// contract, the history holds a decision under the previous model, or
    /// an order or command is live.
    pub fn replace_model(
        &mut self,
        engine: &mut Engine,
        release: mm_core::contracts::ModelRelease,
        now_ns: u64,
    ) -> Result<u64> {
        if self.decision_shadow {
            release.validate()?;
        } else {
            release.admit()?;
        }
        if let Some(old) = &self.model
            && (mm_core::joint::controller::fingerprint(&old.observation_schema)?
                != mm_core::joint::controller::fingerprint(&release.observation_schema)?
                || old.batch_labels != release.batch_labels)
        {
            return Err("changed observation encoding needs canonical history relabeling".into());
        }
        if release.artifact.contract_hash.as_ref()
            != Some(&mm_core::joint::controller::fingerprint(
                &engine.state().config.contract,
            )?)
        {
            return Err("release contract identity mismatch".into());
        }
        release
            .support
            .validate_release(&release.artifact, Some(&engine.state().config.contract))?;
        self.binding.bind_engine(engine)?;
        let sequence = engine.replace_model_refiltered(
            release.artifact.clone(),
            release.initial.clone(),
            release.initial_flow.clone(),
            now_ns,
            &release.support,
            release.maximum_market_age_ns,
        )?;
        self.model = Some(ModelIngress {
            initial: release.initial,
            prior_evidence_hash: release.prior_evidence_hash,
            support: release.support,
            batch_labels: release.batch_labels,
            initial_flow: release.initial_flow,
            maximum_market_age_ns: release.maximum_market_age_ns,
            recovery: release.recovery,
            observation_schema: release.observation_schema,
        });
        Ok(sequence)
    }
    /// Binance: the private transport is up.
    pub fn private_ready(&self) -> bool {
        self.last_private_transport_ns != 0
    }
    /// Derive health only from committed facts and proven transport state.
    /// This method never manufactures account reconciliation or posterior state.
    pub fn refresh_health(&self, engine: &mut Engine, now_ns: u64) -> Result<()> {
        self.binding.bind_engine(engine)?;
        use mm_core::health::{FeedHealth, SystemHealth};
        let state = engine.state();
        let ttl = state
            .config
            .safety_policy
            .health_ttl_ms
            .checked_mul(1_000_000)
            .ok_or("health ttl overflow")?;
        let (book, trade, reference) =
            mm_core::health::public(state, self.last_public_transport_ns, ttl, now_ns)?;
        let private_invalid = state.halted.iter().find(|r| {
            matches!(
                r.as_str(),
                "private_evidence_invalid"
                    | "private_stream_gap"
                    | "private_sequence_unanchored"
                    | "private_connection_lost"
            )
        });
        let private = if let Some(reason) = private_invalid {
            FeedHealth::invalid(reason.clone())
        } else if self.private_ready() {
            mm_core::health::received(Some(self.last_private_transport_ns), None, ttl, now_ns)?
        } else {
            FeedHealth::missing()
        };
        let account = mm_core::health::account(state, ttl, now_ns)?;
        let model = mm_core::health::model(state, ttl, now_ns)?;
        let health = SystemHealth {
            book,
            trade,
            reference,
            private,
            account,
            model,
        };
        if state.system_health.as_ref() != Some(&health) {
            engine.apply(Event::HealthSystem {
                health,
                receive_ns: now_ns,
            })?;
        }
        Ok(())
    }
    pub fn tick_model(&mut self, engine: &mut Engine, now_ns: u64) -> Result<()> {
        self.refresh_health(engine, now_ns)?;
        self.observe_model(engine, None, now_ns)?;
        self.refresh_health(engine, now_ns)
    }
    /// Filtering is atomic with Canonical facts. Timers supply verified
    /// no-message evidence; this layer never delays or invents an own Fill.
    fn observe_model(
        &self,
        engine: &mut Engine,
        signature: Option<&str>,
        now_ns: u64,
    ) -> Result<()> {
        let Some(config) = &self.model else {
            return Ok(());
        };
        if engine.state().model_fault.is_some() {
            *self.shadow_proposal.borrow_mut() = None;
            if !self.decision_shadow {
                Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns)?;
            }
            return Ok(());
        }
        // A persisted posterior is evidence, not an authorization to reuse
        // old time/queue/parameters or to throw it away and wait a fixed
        // period from the prior. One recovery transition: verify identity
        // and causal coverage, reconcile the actual state, refilter the
        // recorded evidence, then reactivate atomically
        // (`reactivate_retained`). Shadow has only public facts to reconcile,
        // so it attempts it here, on every batch until it succeeds; Real
        // attempts it only after a clean account reconciliation
        // (`reconcile`), never on public data alone. Until then: keep
        // collecting authoritative facts, protect orders, never restart from
        // the prior.
        if engine.state().retained_continuous.is_some() && engine.state().continuous_state.is_none()
        {
            // The refilter walks the journal after the retained watermark:
            // attempted at most once per second of kernel time, not on every
            // market message. A failure is a reason to stay frozen (recorded
            // as ModelUnavailable), not an error of the market feed.
            let due = now_ns.saturating_sub(self.reactivation_attempt_ns.get()) >= 1_000_000_000;
            let reactivated =
                if self.decision_shadow && due && engine.state().authority_faults.is_empty() {
                    self.reactivation_attempt_ns.set(now_ns);
                    match self.reactivate_retained(engine, now_ns) {
                        Ok(reactivated) => reactivated,
                        Err(reason) => {
                            if engine.state().model_unavailable.is_none() {
                                engine.apply(Event::ModelUnavailable {
                                    reason: format!(
                                        "retained statistics cannot be reactivated: {reason}"
                                    ),
                                    now_ns,
                                })?;
                            }
                            false
                        }
                    }
                } else {
                    false
                };
            if !reactivated {
                return if self.decision_shadow {
                    Ok(())
                } else {
                    Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns)
                };
            }
        }
        if self.fee_schedule_expired.is_some() {
            // No decision and no rewarm; resting quotes are withdrawn.
            return if self.decision_shadow {
                Ok(())
            } else {
                Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns)
            };
        }
        if engine.state().continuous_state.is_some()
            && engine
                .state()
                .public_sources
                .values()
                .any(|s| s.identified_gap())
            && engine.state().model_unavailable.is_none()
        {
            engine.apply(Event::ModelUnavailable {
                reason: "identified public history gap; conditional reconstruction required".into(),
                now_ns,
            })?;
        }
        if engine.state().model_unavailable.is_some() {
            *self.shadow_proposal.borrow_mut() = None;
            let recoverable = engine.state().retained_continuous.is_some()
                && engine.state().authority_faults.is_empty()
                && !engine
                    .state()
                    .public_sources
                    .values()
                    .any(|source| source.identified_gap());
            if !(recoverable && self.reactivate_retained(engine, now_ns)?) {
                // Missing causal history is not a fresh prior. A verified
                // reconstruction must reactivate the retained posterior
                // before normal filtering.
                return if self.decision_shadow {
                    Ok(())
                } else {
                    Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns)
                };
            }
        }
        // Bootstrap lacks a book/reference/mark by construction. This is not a
        // likelihood event and must not initialize a fictional posterior.
        let inputs = engine.state().reference_price.is_some()
            && engine.state().official_mark.is_some()
            && match &engine.state().system_health {
                Some(h) => h.book.is_healthy(now_ns),
                None => engine.state().book.invalid.is_none(),
            };
        if !inputs {
            if engine.state().continuous_state.is_some() {
                engine.apply(Event::ModelUnavailable {
                    reason: "required observations missing: gap is not survival evidence".into(),
                    now_ns,
                })?;
            }
            // Without them the model cannot be confirmed usable: a resting
            // quote is withdrawn whatever the model's own state.
            return if self.decision_shadow {
                Ok(())
            } else {
                Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns)
            };
        }
        let result = (|| -> Result<()> {
            let received = contracts::delivered(
                engine.state(),
                engine
                    .state()
                    .continuous
                    .as_ref()
                    .ok_or("fixed model absent")?
                    .time_origin_ns,
                now_ns,
                &config.support,
                config.maximum_market_age_ns,
            )?;
            let artifact = engine
                .state()
                .continuous
                .as_ref()
                .ok_or("fixed model absent")?;
            if engine.state().continuous_state.is_none() {
                let initial = artifact.condition(engine.state(), &config.initial, &received)?;
                engine.apply(Event::ObservedPrior {
                    initial: Box::new(initial),
                    flow_id: config.initial_flow.clone(),
                    model_hash: mm_core::joint::controller::fingerprint(&artifact.model)?,
                    evidence_hash: config.prior_evidence_hash.clone(),
                    received: Box::new(received.clone()),
                    now_ns,
                })?;
            } else if artifact.joint.is_some() {
                // A drained frame retains its receipt time. Do not claim
                // silence through queue residence while later receipts may
                // still be waiting; the drained-queue timer advances belief.
                if signature.is_some()
                    && engine
                        .state()
                        .continuous_time
                        .is_some_and(|last| last != received.time)
                {
                    return Ok(());
                }
                if signature.is_none()
                    && engine
                        .state()
                        .continuous_time
                        .is_some_and(|last| last < received.time)
                {
                    let flow_id = artifact.evidence_flow(engine.state(), &config.initial_flow);
                    let coverage_complete =
                        engine.state().system_health.as_ref().is_some_and(|health| {
                            health.book.is_healthy(now_ns)
                                && health.trade.is_healthy(now_ns)
                                && (self.decision_shadow || health.private.is_healthy(now_ns))
                        });
                    engine.apply(Event::JointEvidence {
                        observation: Box::new(mm_core::input::JointFrame {
                            observation: mm_core::joint::belief_qvi::JointObservation::NoMessage {
                                receive_ns: now_ns,
                                coverage_complete,
                            },
                            flow_id,
                            support: config.support.clone(),
                            maximum_market_age_ns: config.maximum_market_age_ns,
                        }),
                        now_ns,
                    })?;
                }
            } else {
                let last = engine
                    .state()
                    .continuous_time
                    .ok_or("posterior time absent")?;
                let base = signature
                    .map(|s| {
                        config.batch_labels.get(s).ok_or_else(|| {
                            format!("received batch outside released observation schema: {s}")
                        })
                    })
                    .transpose()?
                    .cloned()
                    .flatten();
                // The label names the execution change the batch caused, and
                // the flow is the one the last decision left active (the
                // baseline after an intervention, not the initial flow).
                // There is no connector-side no-fill override. Only the
                // released observation law may condition execution state.
                let label = artifact.observation_label(engine.state(), base.as_deref())?;
                let flow_id = artifact.evidence_flow(engine.state(), &config.initial_flow);
                let scheduled = artifact
                    .model
                    .modes
                    .get(
                        engine
                            .state()
                            .continuous_state
                            .as_ref()
                            .ok_or("posterior absent")?
                            .mode,
                    )
                    .and_then(|mode| mode.flows.iter().find(|flow| flow.id == flow_id))
                    .is_some_and(|flow| flow.scheduled.is_some());
                // Equal model times: a zero-time conditional update for an
                // event, nothing for a zero interval without one
                // (`belief_qvi::evidence_step`); never a fault of the feed.
                crate::stage_marks::stamp(crate::stage_marks::Mark::Observe);
                if !mm_core::joint::belief_qvi::evidence_step(
                    last,
                    received.time,
                    label.as_deref(),
                    scheduled,
                )? {
                    return Ok(());
                }
                engine.apply(Event::ContinuousEvidence {
                    flow_id,
                    label,
                    received: received.clone(),
                    options: config.support.propagation(),
                    now_ns,
                    log_likelihood: None,
                })?;
                crate::stage_marks::stamp(crate::stage_marks::Mark::Belief);
            }
            let id = engine
                .state()
                .commands
                .keys()
                .next_back()
                .copied()
                .unwrap_or(0)
                .checked_add(1)
                .ok_or("command id overflow")?;
            // A scheduler that cannot plan (e.g. halted with a pending order) is
            // not model evidence; the driver surfaces it on its own call.
            if engine.state().authority_faults.is_empty()
                && (self.decision_shadow
                    || matches!(
                        engine.next_work(now_ns, id),
                        Ok(Work::DecideContinuous { .. })
                    ))
            {
                use crate::stage_marks::{Mark, stamp};
                self.decisions.set(self.decisions.get() + 1);
                if self.decision_shadow {
                    // A decision that exceeds its compute budget is
                    // ComputeDeadline for this decision only (#110): no
                    // proposal, no new risk; the posterior keeps filtering.
                    *self.shadow_proposal.borrow_mut() =
                        match engine.observe_continuous(received, now_ns) {
                            Ok(proposal) => {
                                self.proposals.set(self.proposals.get() + 1);
                                Some(proposal)
                            }
                            Err(reason) if mm_core::joint::qvi::compute_deadline(&reason) => {
                                self.compute_deadlines.set(self.compute_deadlines.get() + 1);
                                None
                            }
                            Err(reason) => return Err(reason),
                        };
                    stamp(Mark::Qvi);
                    stamp(Mark::Proposal);
                } else {
                    let assessment = match engine.assess_continuous(&received, now_ns) {
                        Ok(assessment) => assessment,
                        Err(reason) if mm_core::joint::qvi::compute_deadline(&reason) => {
                            self.compute_deadlines.set(self.compute_deadlines.get() + 1);
                            Self::cancel_resting(
                                engine,
                                Self::cancel_ttl_ns(engine, config)?,
                                now_ns,
                            )?;
                            return Ok(());
                        }
                        Err(reason) => return Err(reason),
                    };
                    stamp(Mark::Qvi);
                    if assessment.readiness.admits_send() {
                        engine.decide_continuous(received, now_ns)?;
                        self.proposals.set(self.proposals.get() + 1);
                        stamp(Mark::Proposal);
                        stamp(Mark::Admit);
                    } else {
                        engine.record_continuous_assessment(assessment, received)?;
                        Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns)?;
                    }
                }
            }
            Ok(())
        })();
        if !engine.state().authority_faults.is_empty() {
            *self.shadow_proposal.borrow_mut() = None;
            if !self.decision_shadow {
                Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns)?;
            }
        }
        if let Err(reason) = result {
            // Unsupported observations must retain the conditional state and
            // stop decisions; never replace it with an unconditional prior.
            *self.shadow_proposal.borrow_mut() = None;
            if mm_core::joint::qvi::compute_deadline(&reason)
                || mm_core::joint::qvi::outside_value_support(&reason)
            {
                engine.apply(Event::ModelUnavailable { reason, now_ns })?;
            } else {
                engine.apply(Event::ModelFault { reason })?;
            }
            if !self.decision_shadow {
                Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns)?;
            }
        }
        Ok(())
    }
    /// Decisions that ended in ComputeDeadline since the session started.
    pub fn compute_deadlines(&self) -> u64 {
        self.compute_deadlines.get()
    }
    /// Decision evaluations and proposals since the session started.
    pub fn decisions(&self) -> (u64, u64) {
        (self.decisions.get(), self.proposals.get())
    }
    fn cancel_ttl_ns(engine: &Engine, config: &ModelIngress) -> Result<u64> {
        match &config.recovery {
            Some(policy) => Ok(policy.cancel_ttl_ns),
            None => engine
                .state()
                .config
                .safety_policy
                .health_ttl_ms
                .checked_mul(1_000_000)
                .ok_or_else(|| "health ttl overflow".into()),
        }
    }
    /// While the model cannot decide, or cannot be confirmed usable, resting
    /// quotes are withdrawn through the cancel lane: cancels only, never a
    /// reduce, and never while any command is unresolved, so one withdrawal is
    /// outstanding at a time. Not when the scheduler has an emergency (it
    /// cancels itself), unsent commands to expire or an UNKNOWN to reconcile.
    /// A stale book, stale account health, an unarmed deadman or a pending
    /// model review does not hold a cancel back.
    fn cancel_resting(engine: &mut Engine, cancel_ttl_ns: u64, now_ns: u64) -> Result<()> {
        use mm_core::engine::CommandStatus;
        let state = engine.state();
        if state.commands.values().any(|c| {
            !matches!(
                c.status,
                CommandStatus::Confirmed | CommandStatus::Rejected | CommandStatus::Abandoned
            )
        }) || state.orders.values().all(|o| o.order.terminal)
        {
            return Ok(());
        }
        let id = state
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("command id overflow")?;
        let work = engine
            .next_work(now_ns, id)
            .map_err(|reason| format!("protective cancel work selection failed: {reason}"))?;
        if !matches!(
            work,
            Work::DecideContinuous { .. }
                | Work::WaitUntil { .. }
                | Work::RefreshPublicBook
                | Work::RefreshHealth
                | Work::RenewDeadman
        ) {
            return Ok(());
        }
        // The outage is not a halt, so the latched emergency plan is empty
        // here; ask the kernel for the cancels directly. Orders with pending
        // commands are skipped (and excluded above) until reconciled.
        let commands = state
            .resting_cancels(id)
            .map_err(|reason| format!("protective cancel construction failed: {reason}"))?;
        if commands.is_empty() {
            return Ok(());
        }
        let expires_ns = now_ns
            .checked_add(cancel_ttl_ns)
            .ok_or("cancel deadline overflow")?;
        // A refused Prepare is NOT a harmless no-op: with live resting
        // exposure, swallowing it can leave quotes uncancelled indefinitely.
        // Propagate the failure so the existing daemon shutdown/independent
        // protection boundary takes over, retaining WAL/UNKNOWN semantics.
        engine
            .apply(Event::Prepare {
                plan: mm_core::joint::control::Plan { commands },
                now_ns,
                expires_ns,
            })
            .map_err(|reason| format!("protective cancel WAL Prepare failed: {reason}"))?;
        Ok(())
    }
    /// Starts (Some) or stops recording committed batches; returns the
    /// previous recorder with what it collected.
    #[cfg(feature = "offline-tools")]
    pub fn set_observation_tap(&mut self, tap: Option<ObservationTap>) -> Option<ObservationTap> {
        std::mem::replace(&mut self.tap, tap)
    }
    /// Takes the batches recorded since the last call.
    #[cfg(feature = "offline-tools")]
    pub fn take_tapped(&mut self) -> Vec<TappedBatch> {
        self.tap
            .as_mut()
            .map(|t| std::mem::take(&mut t.batches))
            .unwrap_or_default()
    }
    /// Production and fixture adapters use this shared boundary.
    pub fn canonical(&mut self, engine: &mut Engine, frame: Frame, apply_ns: u64) -> Result<u64> {
        // Canonical frames share the same persistent deployment identity as
        // decoded public/private input. Do not let this public entry point
        // apply evidence before the adapter binding has been checked and WALed.
        self.binding.bind_engine(engine)?;
        self.apply_frame(engine, frame, apply_ns, false)
    }
    fn joint_frame(
        &self,
        state: &mm_core::engine::State,
        frame: &Frame,
        signature: Option<&str>,
    ) -> Result<mm_core::input::JointFrame> {
        use mm_core::joint::belief_qvi::{
            CommandCompletionKind, DeliveredCommandCompletion, DeliveredFillLeg, JointObservation,
            ObservationIdentity,
        };
        let config = self
            .model
            .as_ref()
            .ok_or("joint input lacks release ingress")?;
        let artifact = state.continuous.as_ref().ok_or("joint artifact missing")?;
        let identity = ObservationIdentity {
            source: format!("{}/{}", frame.run_id, frame.source),
            epoch: frame.epoch,
            sequence: frame.sequence,
            receive_ns: frame.receive_ns,
            evidence_sha256: frame.evidence_hash.clone(),
        };
        let legs = frame
            .facts
            .iter()
            .filter_map(|fact| match fact {
                mm_core::input::Fact::Fill { order_id, trade } => Some((order_id, trade)),
                _ => None,
            })
            .map(|(id, trade)| {
                let order = state
                    .orders
                    .get(id)
                    .ok_or("delivered fill lacks stable canonical order")?;
                Ok(DeliveredFillLeg {
                    order: mm_core::joint::market::OrderKey {
                        id: *id,
                        generation: order.generation,
                    },
                    trade_id: trade.id,
                    quantity_atoms: trade.quantity,
                    price_atoms: trade.price,
                    fee_atoms: trade.fee,
                    fee_residual: trade.fee_residual,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if unsupported_query(state, frame) {
            return Err(
                "historical query is not a live notification or a no-fill observation".into(),
            );
        }
        let completions = frame
            .facts
            .iter()
            .filter_map(|fact| {
                let mm_core::input::Fact::OrderTerminal {
                    order,
                    total,
                    filled,
                    status,
                    receipt,
                } = fact
                else {
                    return None;
                };
                let amend_cancelled = receipt
                    .as_ref()
                    .is_some_and(|receipt| receipt.outcome == ReceiptOutcome::AmendCancelled);
                if amend_cancelled {
                    // The outcome is correlated to the old target, never the
                    // amendment's uninstalled result generation. The model
                    // supplies the observation label; no generic ACK fallback.
                    let labels: std::collections::BTreeSet<_> = artifact
                        .joint
                        .as_ref()
                        .into_iter()
                        .flat_map(|runtime| &runtime.law.events)
                        .filter_map(|event| event.completion.as_ref())
                        .filter(|completion| {
                            matches!(completion.kind, CommandCompletionKind::AmendCancelled)
                        })
                        .map(|completion| completion.label.as_str())
                        .collect();
                    if labels.len() != 1 {
                        return Some(Err(
                            "amend cancellation lacks a unique released completion label".into(),
                        ));
                    }
                    return Some(Ok(DeliveredCommandCompletion {
                        order: order.clone(),
                        label: (*labels.first().expect("one completion label")).to_owned(),
                        total_atoms: *total,
                        filled_atoms: *filled,
                    }));
                }
                state
                    .orders
                    .get(&order.id)
                    .filter(|managed| managed.reduce_only)
                    .map(|_| {
                        Ok(DeliveredCommandCompletion {
                            order: order.clone(),
                            label: status.clone(),
                            total_atoms: *total,
                            filled_atoms: *filled,
                        })
                    })
            })
            .collect::<Result<Vec<_>>>()?;
        let observation = if !legs.is_empty() || !completions.is_empty() {
            if matches!(
                frame.source.as_str(),
                "private/history" | "private/order-query"
            ) {
                JointObservation::Reconciliation {
                    identity,
                    legs,
                    completions,
                }
            } else {
                JointObservation::Private {
                    identity,
                    legs,
                    completions,
                }
            }
        } else {
            let base = config
                .batch_labels
                .get(signature.ok_or("joint batch lacks observation signature")?)
                .ok_or("canonical batch outside released observation schema")?;
            match base {
                None => JointObservation::Side { identity },
                Some(label) if frame.source.starts_with("public/") => {
                    let trades = frame
                        .facts
                        .iter()
                        .filter_map(|fact| match fact {
                            mm_core::input::Fact::PublicTrade(trade) => Some(trade),
                            _ => None,
                        })
                        .collect::<Vec<_>>();
                    let range =
                        match trades.as_slice() {
                            [] => None,
                            [trade] => Some(
                                trade
                                    .trade_ids
                                    .ok_or("public trade lacks native trade range")?,
                            ),
                            _ => return Err(
                                "joint public batch requires one canonical aggregate trade range"
                                    .into(),
                            ),
                        };
                    JointObservation::Public {
                        identity,
                        label: label.clone(),
                        first_trade_id: range.map(|r| r.0),
                        last_trade_id: range.map(|r| r.1),
                    }
                }
                Some(label) => JointObservation::Other {
                    identity,
                    label: label.clone(),
                },
            }
        };
        Ok(mm_core::input::JointFrame {
            observation,
            flow_id: artifact.evidence_flow(state, &config.initial_flow),
            support: config.support.clone(),
            maximum_market_age_ns: config.maximum_market_age_ns,
        })
    }
    fn apply_frame(
        &mut self,
        engine: &mut Engine,
        frame: Frame,
        apply_ns: u64,
        public_transport: bool,
    ) -> Result<u64> {
        crate::stage_marks::stamp(crate::stage_marks::Mark::Decode);
        let private_frame = frame.source.starts_with("private/");
        let repeated = engine.state().public_duplicate(&frame)?
            || engine
                .state()
                .source_sequences
                .get(&frame.source)
                .is_some_and(|(seq, hash)| *seq == frame.sequence && *hash == frame.evidence_hash);
        if repeated {
            return Ok(engine.state().sequence);
        }
        // Historical query arrival is exogenous. Only positive fill records
        // have an implemented reconciliation likelihood; an empty page, cash
        // or order snapshot does not certify absence of unreported fills.
        let unsupported_query = unsupported_query(engine.state(), &frame);
        if unsupported_query {
            Self::suspend_query_model(
                engine,
                "historical account query lacks a joint observation contract",
            )?;
        }
        // Content is read from the canonical state before the batch: the
        // book its trades hit and the queue its fills came from.
        // A batch whose content cannot be quantized still reaches the core;
        // its signature is then outside every released schema (refused).
        // Compute content once from pre-batch canonical state. Private source
        // names are part of the event kind because account/order user-stream
        // events can carry no canonical market or fill facts; they must not
        // collapse to the same empty signature.
        let schema = self.model.as_ref().map(|m| &m.observation_schema);
        #[cfg(feature = "offline-tools")]
        let schema = schema.or_else(|| self.tap.as_ref().map(|t| &t.schema));
        let (signature, _content) = schema
            .map(|schema| {
                observation::content(engine.state(), &frame.facts)
                    .map(|mut content| {
                        if frame.source.starts_with("private/") {
                            content.kinds = if content.kinds.is_empty() {
                                frame.source.clone()
                            } else {
                                format!("{}+{}", frame.source, content.kinds)
                            };
                        }
                        let signature = schema.signature(&content);
                        (signature, Some(content))
                    })
                    .unwrap_or_else(|e| (format!("unquantized:{e}"), None))
            })
            .map_or((None, None), |(signature, content)| {
                (Some(signature), content)
            });
        let metadata_only = engine.state().public_reconstruction(&frame)?
            || frame.facts.iter().any(|fact| {
                matches!(fact,
                mm_core::input::Fact::PublicObservation(observation) if observation.historical)
            })
            || frame.facts.iter().all(|f| {
                matches!(
                    f,
                    mm_core::input::Fact::PublicObservation(_)
                        | mm_core::input::Fact::AuthorityObservation(_)
                )
            });
        let joint = if !unsupported_query
            && !metadata_only
            && (engine.state().continuous_joint.is_some()
                || engine
                    .state()
                    .retained_continuous
                    .as_ref()
                    .is_some_and(|retained| retained.joint.is_some()))
            && engine.state().model_fault.is_none()
        {
            match self.joint_frame(engine.state(), &frame, signature.as_deref()) {
                Ok(input) => Some(Box::new(input)),
                Err(reason) => {
                    engine.apply(Event::ModelFault { reason })?;
                    None
                }
            }
        } else {
            None
        };
        #[cfg(feature = "offline-tools")]
        let tapped_frame = self.tap.as_ref().map(|_| frame.clone());
        let sequence = engine.apply(Event::EvidenceApplied {
            frame: Box::new(frame),
            applied_ns: apply_ns,
            public_transport,
            joint,
        })?;
        crate::stage_marks::stamp(crate::stage_marks::Mark::Book);
        if private_frame {
            crate::stage_marks::stamp(crate::stage_marks::Mark::Private);
        }
        #[cfg(feature = "offline-tools")]
        if let Some(tap) = &mut self.tap {
            tap.batches.push(TappedBatch {
                frame: tapped_frame.ok_or("observation tap frame missing")?,
                training_exclusion: if unsupported_query {
                    Some("historical query lacks a joint observation contract".into())
                } else if metadata_only {
                    Some("metadata or historical reconstruction is not a new model sample".into())
                } else {
                    None
                },
                signature: signature.clone().ok_or("observation tap schema missing")?,
                content: _content,
                apply_ns,
                causal_gap: engine
                    .state()
                    .public_sources
                    .iter()
                    .find(|(_, cursor)| cursor.identified_gap())
                    .map(|(source, cursor)| format!("{source}: {:?}", cursor.gap)),
            });
        }
        if metadata_only || unsupported_query {
            self.refresh_health(engine, apply_ns)?;
            return Ok(sequence);
        }
        self.refresh_health(engine, apply_ns)?;
        self.observe_model(engine, signature.as_deref(), apply_ns)?;
        self.refresh_health(engine, apply_ns)?;
        Ok(sequence)
    }
    /// Validity is supplied by the actual request/freshness contract. An
    /// unbounded or unknown expiry is recorded as unknown, never permission
    /// to quote. The two endpoints keep separate canonical source identities.
    #[allow(clippy::too_many_arguments)]
    pub fn official_at_with_validity(
        &mut self,
        engine: &mut Engine,
        endpoint: &str,
        raw: &[u8],
        receive_ns: u64,
        wall_time_ns: Option<u64>,
        clock_offset_ms: Option<(i64, i64)>,
        valid_until_ns: Option<u64>,
    ) -> Result<u64> {
        let rate_limits = if endpoint == "/fapi/v1/exchangeInfo" {
            let validated = (|| {
                crate::instrument::validate_orders(
                    &self.binding,
                    raw,
                    engine.state().config.maximum_orders,
                )?;
                if valid_until_ns.is_some_and(|until| until <= receive_ns) {
                    return Err("official rules validity already expired at receipt".into());
                }
                crate::binance_request_load::parse_limits(raw)
            })();
            match validated {
                Ok(limits) => limits,
                Err(reason) => {
                    engine.apply(Event::Trip {
                        reason: "exchange_rules_changed".into(),
                    })?;
                    return Err(reason);
                }
            }
        } else if endpoint == "/fapi/v1/time" && clock_offset_ms.is_some() {
            BTreeMap::new()
        } else {
            return Err("unsupported or unmeasured official response".into());
        };
        let source = format!("official{endpoint}");
        let sequence = engine
            .state()
            .source_sequences
            .get(&source)
            .map_or(Ok(1), |(s, _)| {
                s.checked_add(1).ok_or("official source sequence overflow")
            })?;
        let evidence_hash = crate::hash(raw);
        let observation = mm_core::input::AuthorityObservation {
            endpoint: endpoint.into(),
            evidence_hash: evidence_hash.clone(),
            contract_sha256: mm_core::joint::controller::fingerprint(&self.binding.contract)?,
            receive_ns,
            wall_time_ns,
            valid_until_ns,
            clock_offset_ms,
            accounting_time_policy: None,
            rate_limits,
        };
        self.canonical(
            engine,
            Frame {
                epoch: 1,
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source,
                sequence,
                receive_ns,
                wall_time_ns: wall_time_ns.unwrap_or(0),
                exchange_time_ns: None,
                evidence_hash,
                facts: vec![mm_core::input::Fact::AuthorityObservation(observation)],
                delivered: None,
                continuous: None,
            },
            receive_ns.max(engine.state().clock_ns),
        )
    }
    pub fn public(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
    ) -> Result<Option<u64>> {
        self.public_at(engine, raw, receive_ns, receive_ns)
    }
    pub fn public_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
    ) -> Result<Option<u64>> {
        self.public_provenance_at(engine, raw, receive_ns, apply_ns, None, None)
    }
    pub fn public_provenance_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
        connection: Option<u32>,
        wall_time_ns: Option<u64>,
    ) -> Result<Option<u64>> {
        self.binding.bind_engine(engine)?;
        if let Some(connection) = connection {
            if self
                .last_public_connection
                .is_some_and(|old| connection < old)
            {
                engine.apply(Event::ModelFault {
                    reason: "backward public connection".into(),
                })?;
                return Err("backward public connection".into());
            }
            if self
                .last_public_connection
                .is_some_and(|old| connection != old)
            {
                self.disconnect_public(engine, "public connection epoch changed")?;
            }
            self.last_public_connection = Some(connection);
        }
        // Connection transitions are transport evidence even when the first
        // packet on the new connection repeats an exchange event.
        let packet = crate::market::PublicPacket::new(raw);
        let observation = self.market.observation(&packet);
        if let Ok(observation) = &observation {
            match engine
                .state()
                .public_sources
                .get(observation.stream.source())
                .map_or(Ok(false), |cursor| -> Result<bool> {
                    Ok(cursor.duplicate(observation)? && !cursor.reconstructs_depth(observation))
                }) {
                Ok(true) => return Ok(None),
                Err(reason) => {
                    engine.apply(Event::ModelFault {
                        reason: reason.clone(),
                    })?;
                    return Err(reason);
                }
                Ok(false) => {}
            }
        }
        if let Ok(mut observation) = observation.clone()
            && observation.stream == mm_core::input::PublicStream::AggregateTrade
            && engine
                .state()
                .public_sources
                .get(observation.stream.source())
                .and_then(|cursor| cursor.native_sequence)
                .zip(observation.native_sequence)
                .is_some_and(|(high, id)| id < high)
        {
            // Late missing public evidence is not replayed into today's BBO,
            // trade or past policy. Preserve the complete observed trade so a
            // verified conditional reconstruction has price/quantity/side,
            // not only an identity hash.
            let historical_trade = self.market.decode_historical_trade(&packet, receive_ns)?;
            observation.historical = true;
            observation.connection = connection;
            observation.environment = connection.map(|_| {
                match self.binding.environment {
                    crate::Environment::Live => "live",
                    crate::Environment::Demo => "demo",
                }
                .into()
            });
            let source = observation.stream.source().to_owned();
            let sequence = engine
                .state()
                .source_sequences
                .get(&source)
                .map_or(Ok(1), |(s, _)| {
                    s.checked_add(1).ok_or("public source sequence overflow")
                })?;
            let exchange_time_ns = crate::market::exchange_time_ns(&observation)?;
            let evidence_hash = observation.raw_sha256.clone();
            let frame = Frame {
                epoch: observation.epoch,
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source,
                sequence,
                receive_ns,
                wall_time_ns: wall_time_ns.unwrap_or(0),
                exchange_time_ns,
                evidence_hash,
                facts: vec![
                    mm_core::input::Fact::PublicObservation(observation),
                    historical_trade,
                ],
                delivered: None,
                continuous: None,
            };
            let result = self.apply_frame(engine, frame, apply_ns, false);
            if let Err(reason) = &result {
                engine.apply(Event::ModelFault {
                    reason: reason.clone(),
                })?;
            } else if engine.state().continuous_state.is_some()
                && engine.state().model_unavailable.is_none()
            {
                engine.apply(Event::ModelUnavailable {
                    reason: "late historical evidence requires conditional reconstruction".into(),
                    now_ns: apply_ns,
                })?;
            }
            return result.map(Some);
        }
        let mut next = self.market.clone();
        next.sync_sequences(engine.state());
        let mut facts_committed = false;
        // Any frame on the public connection proves it alive at `receive_ns`;
        // health derived while committing this frame must already see that.
        let previous = std::mem::replace(&mut self.last_public_transport_ns, receive_ns);
        let committed = (|| {
            let Some(mut frame) = next.decode_canonical_packet(
                &packet,
                observation,
                receive_ns,
                &engine.state().book,
            )?
            else {
                self.refresh_health(engine, apply_ns)?;
                return Ok(None);
            };
            frame.wall_time_ns = wall_time_ns.unwrap_or(0);
            for fact in &mut frame.facts {
                if let mm_core::input::Fact::PublicObservation(observation) = fact {
                    observation.connection = connection;
                    observation.environment = connection.map(|_| {
                        match self.binding.environment {
                            crate::Environment::Live => "live",
                            crate::Environment::Demo => "demo",
                        }
                        .into()
                    });
                }
            }
            // Canonical facts, including BookInvalid, must reach the durable
            // core even when statistical observations are not supported. Do not
            // attach a placeholder ContinuousObservation without Delivered.
            // Commit adapter cursors only after the core accepts the frame.
            let kernel_health = self.kernel_health;
            let (source, sequence, hash) = (
                frame.source.clone(),
                frame.sequence,
                frame.evidence_hash.clone(),
            );
            let result = self.apply_frame(engine, frame, apply_ns, kernel_health);
            facts_committed = engine
                .state()
                .source_sequences
                .get(&source)
                .is_some_and(|(seq, h)| *seq == sequence && *h == hash);
            result.map(Some)
        })();
        match committed {
            // A frame without facts leaves the book unchanged but may still
            // advance adapter cursors (the Binance snapshot bridge).
            Ok(sequence) => {
                self.market = next;
                Ok(sequence)
            }
            Err(reason) => {
                if facts_committed {
                    self.market = next;
                } else {
                    self.last_public_transport_ns = previous;
                }
                // A rejected source event cannot leave a previously usable
                // model quoting through an unidentified gap or conflict.
                engine.apply(Event::ModelFault {
                    reason: format!("public evidence rejected: {reason}"),
                })?;
                Err(reason)
            }
        }
    }
    pub fn private(&mut self, engine: &mut Engine, raw: &[u8], receive_ns: u64) -> Result<u64> {
        self.private_at(engine, raw, receive_ns, receive_ns)
    }
    pub fn private_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
    ) -> Result<u64> {
        self.private_provenance_at(engine, raw, receive_ns, apply_ns, None, None)
    }
    pub fn private_provenance_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
        wall_time_ns: Option<u64>,
        connection: Option<u32>,
    ) -> Result<u64> {
        self.binding.check_state(engine.state())?;
        if let Some(connection) = connection {
            if self
                .last_private_connection
                .is_some_and(|old| connection < old)
            {
                return Err("backward private connection".into());
            }
            if self
                .last_private_connection
                .is_some_and(|old| old != connection)
            {
                self.disconnect(engine, true)?;
                self.private_epoch = self
                    .private_epoch
                    .checked_add(1)
                    .ok_or("private epoch overflow")?;
            }
            self.last_private_connection = Some(connection);
        }
        let result = self.private_inner(engine, raw, receive_ns, apply_ns, wall_time_ns);
        if result.is_err() {
            engine.apply(Event::Trip {
                reason: "private_evidence_invalid".into(),
            })?;
        }
        result
    }
    fn private_facts(
        &mut self,
        state: &mm_core::engine::State,
        evidence: &private::PrivateEvidence,
        receive_ns: u64,
    ) -> Result<(Vec<mm_core::input::Fact>, usize)> {
        let v = evidence.raw.get("data").unwrap_or(&evidence.raw);
        let (mut facts, external) = self.fills.facts(&self.binding, state, evidence)?;
        // Keep the terminal in the very same canonical/WAL transaction as
        // its last TRADE. The joint law consumes one notification, not two
        // independent hazards; the ledger still books only the actual fill.
        if v["e"] == "ORDER_TRADE_UPDATE" {
            let status = v["o"]["X"].as_str().ok_or("private order status absent")?;
            if matches!(
                status,
                "FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "REJECTED"
            ) {
                for observed in &evidence.orders {
                    let Some(id) = observed
                        .client_id
                        .as_deref()
                        .and_then(|id| self.binding.order_id(id).ok())
                    else {
                        continue;
                    };
                    let managed = state
                        .orders
                        .get(&id)
                        .ok_or("terminal for unknown managed order")?;
                    if observed.side != managed.order.side {
                        return Err("terminal side conflicts with managed order".into());
                    }
                    let mut receipts = state.commands.iter().filter_map(|(&command_id, intent)| {
                        if !matches!(
                            intent.command.action,
                            Action::Reduce { .. } | Action::Post { .. } | Action::Cancel { .. }
                        ) {
                            return None;
                        }
                        crate::reconcile::private_terminal_receipt(
                            &self.binding,
                            state,
                            command_id,
                            observed,
                            receive_ns,
                        )
                        .ok()
                    });
                    let mut receipt = receipts.next();
                    if receipts.next().is_some() {
                        return Err("ambiguous private terminal command".into());
                    }
                    if receipt.is_none() {
                        if let Some((command_id, total, filled)) = correlated_cancelled_amendment(
                            &self.binding,
                            state,
                            receive_ns,
                            evidence,
                        )? {
                            receipt = Some(Receipt {
                                command_id,
                                outcome: ReceiptOutcome::AmendCancelled,
                                total,
                                filled,
                                terminal: true,
                                evidence: evidence.evidence_hash.clone(),
                            });
                        }
                    }
                    if status == "REJECTED" {
                        if let Some(receipt) = &mut receipt {
                            receipt.outcome = ReceiptOutcome::Rejected;
                        }
                    }
                    facts.push(mm_core::input::Fact::OrderTerminal {
                        order: mm_core::joint::market::OrderKey {
                            id,
                            generation: managed.generation,
                        },
                        total: observed.total,
                        filled: observed.filled,
                        status: status.into(),
                        receipt,
                    });
                }
            }
        }
        Ok((facts, external))
    }
    fn private_inner(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
        wall_time_ns: Option<u64>,
    ) -> Result<u64> {
        self.binding.bind_engine(engine)?;
        let evidence = private::decode(&self.binding, raw)?;
        let v = evidence.raw.get("data").unwrap_or(&evidence.raw);
        let source = v["e"].as_str().ok_or("missing private event")?;
        let source = format!("private/{}", source.trim_end_matches("_snapshot"));
        let mut next = self.clone();
        let (facts, external) = next.private_facts(engine.state(), &evidence, receive_ns)?;
        let event = v["e"].as_str();
        let requires_account_refresh = external > 0
            || !evidence.orders.is_empty()
            || !evidence.removed.is_empty()
            || matches!(
                event,
                Some("ACCOUNT_UPDATE" | "MARGIN_CALL" | "ACCOUNT_CONFIG_UPDATE")
            );
        // Commit the risk lock before this private frame can advance the
        // model. Otherwise a stale account health snapshot could authorize a
        // decision in between observing the event and applying its halt.
        if requires_account_refresh {
            engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?;
        }
        let halt = match event {
            Some("MARGIN_CALL") => Some(MARGIN_CALL_HALT),
            Some("ACCOUNT_CONFIG_UPDATE") => Some(ACCOUNT_MODE_HALT),
            Some("listenKeyExpired") => Some("private_connection_lost"),
            Some(
                "ALGO_UPDATE"
                | "STRATEGY_UPDATE"
                | "GRID_UPDATE"
                | "CONDITIONAL_ORDER_TRIGGER_REJECT",
            ) => Some(EXTERNAL_ALGO_HALT),
            _ => None,
        };
        if let Some(reason) = halt {
            engine.apply(Event::Trip {
                reason: reason.into(),
            })?;
        }
        // A venue forced close (ADL, liquidation, settlement) is a fact of its
        // own: it halts new risk with its cause, not only an account refresh.
        let mut forced: Vec<&'static str> = evidence
            .fills
            .iter()
            .filter_map(|f| f.client_id.as_deref())
            .chain(
                evidence
                    .orders
                    .iter()
                    .filter_map(|o| o.client_id.as_deref()),
            )
            .filter_map(forced_close_halt)
            .chain(
                evidence
                    .removed
                    .iter()
                    .filter(|r| r.reason.as_deref() == Some("liquidation"))
                    .map(|_| LIQUIDATION_EXECUTION_HALT),
            )
            .collect();
        forced.sort_unstable();
        forced.dedup();
        for reason in forced {
            engine.apply(Event::Trip {
                reason: reason.into(),
            })?;
        }
        let sequence = engine
            .state()
            .source_sequences
            .get(&source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("private source sequence overflow")
            })?;
        let frame = Frame {
            epoch: self.private_epoch,
            run_id: self.binding.deployment.clone(),
            identity: self.binding.contract.identity.clone(),
            source,
            sequence,
            receive_ns,
            wall_time_ns: wall_time_ns.unwrap_or(0),
            exchange_time_ns: v["T"]
                .as_u64()
                .or(v["E"].as_u64())
                .map(|ms| {
                    ms.checked_mul(1_000_000)
                        .ok_or("private exchange timestamp overflow")
                })
                .transpose()?,
            evidence_hash: evidence.evidence_hash.clone(),
            facts,
            delivered: None,
            continuous: None,
        };
        let source = frame.source.clone();
        let evidence_hash = frame.evidence_hash.clone();
        let result = next.canonical(engine, frame, apply_ns);
        let committed = engine
            .state()
            .source_sequences
            .get(&source)
            .is_some_and(|(s, h)| *s == sequence && *h == evidence_hash);
        if committed {
            next.last_private_transport_ns = receive_ns;
            *self = next.clone();
        }
        let seq = result?;
        // Account/order changes and event-specific halts were risk-locked
        // before the model-facing canonical frame.
        next.last_private_transport_ns = receive_ns;
        *self = next;
        Ok(seq)
    }
    pub fn disconnect(&mut self, engine: &mut Engine, private: bool) -> Result<()> {
        self.binding.bind_engine(engine)?;
        if private {
            engine.apply(Event::Trip {
                reason: "private_connection_lost".into(),
            })?;
            self.last_private_transport_ns = 0;
        } else {
            self.disconnect_public(engine, "public_connection_lost")?;
        }
        Ok(())
    }
    /// The public connection's evidence ends here: the book is invalid until
    /// a fresh snapshot, for `reason`.
    pub fn disconnect_public(&mut self, engine: &mut Engine, reason: &str) -> Result<()> {
        self.binding.bind_engine(engine)?;
        engine.apply(Event::BookInvalid {
            reason: reason.into(),
        })?;
        self.last_public_transport_ns = 0;
        self.market.disconnect()?;
        if engine.state().continuous_state.is_some() && engine.state().model_unavailable.is_none() {
            engine.apply(Event::ModelUnavailable {
                reason: reason.into(),
                now_ns: engine.state().clock_ns,
            })?;
        }
        Ok(())
    }
    pub fn transport_deadlines(&self, ttl_ns: u64) -> Option<(u64, u64)> {
        if self.last_private_transport_ns == 0 || self.last_public_transport_ns == 0 {
            return None;
        }
        Some((
            self.last_public_transport_ns.checked_add(ttl_ns)?,
            self.last_private_transport_ns.checked_add(ttl_ns)?,
        ))
    }
    pub fn transport(&mut self, engine: &mut Engine, private: bool, now_ns: u64) -> Result<u64> {
        self.transport_at(engine, private, now_ns, now_ns)
    }
    pub fn transport_at(
        &mut self,
        engine: &mut Engine,
        private: bool,
        now_ns: u64,
        apply_ns: u64,
    ) -> Result<u64> {
        self.binding.bind_engine(engine)?;
        let source = if private {
            "private/transport"
        } else {
            "public/transport"
        };
        let sequence = engine
            .state()
            .source_sequences
            .get(source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("transport sequence overflow")
            })?;
        let evidence_hash = crate::hash(format!("{source}:{sequence}:{now_ns}").as_bytes());
        let sequence = engine.apply(Event::EvidenceApplied {
            frame: Box::new(Frame {
                epoch: if private {
                    self.private_epoch
                } else {
                    self.last_public_connection.map_or(1, |c| u64::from(c) + 1)
                },
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source: source.into(),
                sequence,
                receive_ns: now_ns,
                wall_time_ns: 0,
                exchange_time_ns: None,
                evidence_hash,
                facts: vec![],
                delivered: None,
                continuous: None,
            }),
            applied_ns: apply_ns,
            public_transport: false,
            joint: None,
        })?;
        if private {
            self.last_private_transport_ns = now_ns;
        } else {
            self.last_public_transport_ns = now_ns;
        }
        Ok(sequence)
    }
    pub fn apply_history(
        &mut self,
        engine: &mut Engine,
        evidence: &crate::private::PrivateEvidence,
        extra: Vec<mm_core::input::Fact>,
        now_ns: u64,
    ) -> Result<u64> {
        self.binding.bind_engine(engine)?;
        let mut registry = self.fills.clone();
        let (mut facts, external) = registry.facts(&self.binding, engine.state(), evidence)?;
        facts.extend(extra);
        let source = "private/history";
        let sequence = engine
            .state()
            .source_sequences
            .get(source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("history sequence overflow")
            })?;
        let sequence = self.apply_frame(
            engine,
            Frame {
                epoch: 1,
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source: source.into(),
                sequence,
                receive_ns: now_ns,
                wall_time_ns: 0,
                exchange_time_ns: None,
                evidence_hash: evidence.evidence_hash.clone(),
                facts,
                delivered: None,
                continuous: None,
            },
            now_ns,
            false,
        )?;
        // As on the stream: the reconciliation that follows decides whether
        // the account still agrees with the ledger.
        let sequence = if external > 0 {
            engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?
        } else {
            sequence
        };
        self.fills = registry;
        Ok(sequence)
    }
    /// Preserve the original posterior before a query changes canonical facts.
    /// Query timing is neither a spontaneous notification hazard nor proof
    /// of no fill; a later timer cannot repair that missing observation law.
    fn suspend_query_model(engine: &mut Engine, reason: &str) -> Result<()> {
        if engine.state().continuous_state.is_some()
            && engine.state().model_fault.is_none()
            && engine.state().model_unavailable.is_none()
        {
            engine.apply(Event::ModelUnavailable {
                reason: reason.into(),
                now_ns: engine.state().clock_ns,
            })?;
        }
        Ok(())
    }
    /// See `clear_shutdown_on_reconcile`.
    pub fn set_clear_shutdown_on_reconcile(&mut self, clear: bool) {
        self.clear_shutdown_on_reconcile = clear;
    }
    /// The bound fee schedule is no longer in effect (wall clock, checked by
    /// the service): the fee gate cannot judge quotes any more. Takes the
    /// model-outage path once (`Event::ModelUnavailable` with `reason`, which
    /// abandons unsent posts and amends), then holds every new decision and
    /// withdraws resting quotes through the cancel lane for the rest of the
    /// run: model inputs do not rewarm it. A restart refuses to start until
    /// the configuration carries a schedule in effect. Returns whether this
    /// call latched it.
    pub fn expire_fee_schedule(
        &mut self,
        engine: &mut Engine,
        reason: &str,
        now_ns: u64,
    ) -> Result<bool> {
        self.binding.bind_engine(engine)?;
        if self.fee_schedule_expired.is_some() {
            return Ok(false);
        }
        self.fee_schedule_expired = Some(reason.to_owned());
        let state = engine.state();
        if state.model_fault.is_none()
            && state.continuous.is_some()
            && state.continuous_state.is_some()
        {
            engine.apply(Event::ModelUnavailable {
                reason: reason.to_owned(),
                now_ns,
            })?;
        }
        Ok(true)
    }
    /// See `expire_fee_schedule`.
    pub fn fee_schedule_expired(&self) -> Option<&str> {
        self.fee_schedule_expired.as_deref()
    }
    /// See `clear_clock_halt_on_reconcile`.
    pub fn set_clear_clock_halt_on_reconcile(&mut self, clear: bool) {
        self.clear_clock_halt_on_reconcile = clear;
    }
    /// Halts a complete reconciliation clears.
    pub(crate) fn reconcile_clears(&self) -> Vec<&'static str> {
        let mut halts = vec![
            "private_evidence_invalid",
            "private_stream_gap",
            // A delta before its snapshot: a complete reconciliation covers
            // whatever the unanchored stream could have missed.
            "private_sequence_unanchored",
            "private_snapshot_missing",
            "private_connection_lost",
            "account_refresh_required",
            // Recovery reads accountConfig and symbolConfig again, and does
            // not commit if a config update arrived after that read.
            ACCOUNT_MODE_HALT,
            // Latched after too many unconverged cycles; a clean one is the
            // convergence it waited for.
            crate::driver::RECOVERY_NOT_CONVERGING_HALT,
        ];
        if self.clear_shutdown_on_reconcile {
            halts.push(mm_core::engine::SHUTDOWN_HALT);
        }
        if self.clear_clock_halt_on_reconcile {
            halts.push(crate::clock_check::SERVER_CLOCK_HALT);
        }
        halts
    }
    /// Rebuild the retained information state from the exact Core journal
    /// suffix and reactivate it only when that suffix contains no unresolved
    /// causal gap. This is a deterministic recovery path, not a time-based
    /// rewarm and not a reset to the release prior.
    fn reactivate_retained(&self, engine: &mut Engine, now_ns: u64) -> Result<bool> {
        if engine.state().model_fault.is_some() {
            return Ok(false);
        }
        let Some(retained) = engine.state().retained_continuous.clone() else {
            return Ok(false);
        };
        if retained.observation_interrupted {
            return Ok(false);
        }
        let Some(config) = self.model.clone() else {
            return Ok(false);
        };
        let Some(filtered) = retained.filtered_sources.clone() else {
            return Ok(false);
        };
        if engine
            .state()
            .public_sources
            .values()
            .any(|source| source.identified_gap())
        {
            return Ok(false);
        }
        let artifact = engine
            .state()
            .continuous
            .clone()
            .ok_or("retained statistics lack installed artifact")?;
        if mm_core::joint::controller::fingerprint(&artifact)? != retained.artifact_sha256 {
            return Err("retained statistics belong to another artifact".into());
        }
        let base_state_sequence = filtered.core_sequence;
        // This pass must finish before the first receive: otherwise even a
        // later refusal has already treated a missing interval as survival.
        if recovery_history_problem(engine, base_state_sequence, artifact.joint.is_some())?
            .is_some()
        {
            *self.shadow_proposal.borrow_mut() = None;
            if !self.decision_shadow {
                Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, &config)?, now_ns)?;
            }
            return Ok(false);
        }
        if artifact.joint.is_some() {
            return self.reactivate_joint(engine, &retained, &config, now_ns);
        }
        let mut information = retained.information.clone();
        let mut model_time = retained.model_time;
        let mut batch_time = retained.batch_time;
        let mut active_flow = retained
            .active_flow
            .clone()
            .unwrap_or_else(|| config.initial_flow.clone());
        let mut likelihood = retained.likelihood.clone();
        let mut risk_resources = retained.risk_resources.clone();
        let mut reconstruction_unsupported = false;
        let base = engine.visit_state_history_after(
            base_state_sequence,
            |sequence, before, event, after| {
                if matches!(
                    event,
                    Event::ContractChanged { .. }
                        | Event::InstallContinuous { .. }
                        | Event::ReplaceObservedModel { .. }
                ) {
                    return Err("statistical recovery crosses a model/contract replacement".into());
                }
                if let Event::ContinuousDecision { .. } = event {
                    information = after
                        .continuous_state
                        .clone()
                        .ok_or("recorded decision lost continuous state")?;
                    model_time = after
                        .continuous_time
                        .ok_or("recorded decision lost continuous time")?;
                    active_flow = after
                        .continuous_flow
                        .clone()
                        .ok_or("recorded decision lost active flow")?;
                    risk_resources = after.continuous_resources.clone();
                    return Ok(());
                }
                if reconstruction_unsupported {
                    return Ok(());
                }
                let (frame, applied_ns) = match event {
                    Event::EvidenceApplied {
                        frame, applied_ns, ..
                    } => (frame.as_ref(), *applied_ns),
                    Event::EvidenceFrame(frame) => (frame.as_ref(), frame.receive_ns),
                    _ => return Ok(()),
                };
                let gap_identified = !before
                    .public_sources
                    .get(&frame.source)
                    .is_some_and(|source| source.identified_gap())
                    && after
                        .public_sources
                        .get(&frame.source)
                        .is_some_and(|source| source.identified_gap());
                let metadata_only = !gap_identified
                    && (before.public_reconstruction(frame)?
                        || frame.facts.iter().all(|fact| {
                            matches!(
                                fact,
                                mm_core::input::Fact::PublicObservation(_)
                                    | mm_core::input::Fact::AuthorityObservation(_)
                            )
                        }));
                if metadata_only {
                    return Ok(());
                }
                let mut content = mm_core::observation::content(before, &frame.facts)?;
                if gap_identified {
                    // Gap discovery is a causal observation at the time Core
                    // learns it. It is not a trade at a fabricated historical
                    // time, and it must have its own released observation law.
                    content.kinds = format!("public_gap:{}", frame.source);
                    content.trades = [None, None];
                    content.fills = [None, None];
                    content.imbalance = None;
                    content.queue = [None, None];
                    content.queue_unknown = [false, false];
                    content.external_deviation_ticks = None;
                } else if frame.source.starts_with("private/") {
                    content.kinds = if content.kinds.is_empty() {
                        frame.source.clone()
                    } else {
                        format!("{}+{}", frame.source, content.kinds)
                    };
                }
                let signature = config.observation_schema.signature(&content);
                let Some(base_label) = config.batch_labels.get(&signature).cloned() else {
                    // The exact evidence remains in the journal. A release that
                    // does not identify this delayed/gap-conditioned observation
                    // cannot safely reconstruct the posterior, so remain frozen.
                    reconstruction_unsupported = true;
                    return Ok(());
                };
                let received = contracts::delivered(
                    after,
                    artifact.time_origin_ns,
                    applied_ns,
                    &config.support,
                    config.maximum_market_age_ns,
                )?;
                let mut conditioned = after.clone();
                conditioned.continuous_state = Some(information.clone());
                conditioned.continuous_time = Some(model_time);
                conditioned.continuous_flow = Some(active_flow.clone());
                let label = artifact.observation_label(&conditioned, base_label.as_deref())?;
                let scheduled = artifact
                    .model
                    .modes
                    .get(information.mode)
                    .and_then(|mode| mode.flows.iter().find(|flow| flow.id == active_flow))
                    .is_some_and(|flow| flow.scheduled.is_some());
                // The live filter's rule, so recovery reproduces it exactly.
                if !mm_core::joint::belief_qvi::evidence_step(
                    model_time,
                    received.time,
                    label.as_deref(),
                    scheduled,
                )
                .map_err(|e| format!("recovery batch {sequence}: {e}"))?
                {
                    return Ok(());
                }
                let (next, log_likelihood) = match (scheduled, label.as_deref()) {
                    (true, None) => (information.clone(), 0.0),
                    (true, Some(label)) => artifact.propagation_model().receive(
                        &information,
                        &active_flow,
                        batch_time.ok_or("scheduled recovery lacks batch clock")?,
                        received.time,
                        Some(label),
                        &config.support.propagation(),
                    )?,
                    (false, label) => artifact.propagation_model().receive(
                        &information,
                        &active_flow,
                        model_time,
                        received.time,
                        label,
                        &config.support.propagation(),
                    )?,
                };
                if !log_likelihood.is_finite() {
                    return Err("nonfinite recovered evidence likelihood".into());
                }
                let next = artifact.condition(&conditioned, &next, &received)?;
                artifact.dense_value()?.domain.weights(&next)?;
                artifact.check_received(&conditioned, &next, &received)?;
                information = next;
                model_time = received.time;
                if label.is_some() {
                    batch_time = Some(received.time);
                }
                risk_resources = artifact
                    .model
                    .risk_budgets
                    .iter()
                    .map(|budget| information.coordinates[budget.axis])
                    .collect();
                let (batches, cumulative) = likelihood
                    .as_ref()
                    .map_or((0, 0.0), |record| (record.batches, record.cumulative));
                likelihood = Some(mm_core::engine::LikelihoodRecord {
                    time: received.time,
                    flow_id: active_flow.clone(),
                    label,
                    log_likelihood,
                    batches: batches
                        .checked_add(1)
                        .ok_or("recovery batch counter overflow")?,
                    cumulative: cumulative + log_likelihood,
                });
                Ok(())
            },
        )?;

        if base.continuous_time != Some(retained.model_time)
            || base.continuous_flow != retained.active_flow
            || base.continuous_state.as_ref().is_none_or(|state| {
                mm_core::joint::controller::fingerprint(state).ok()
                    != mm_core::joint::controller::fingerprint(&retained.information).ok()
            })
            || reconstruction_unsupported
        {
            return Ok(false);
        }

        let current = engine.state();
        let received = contracts::delivered(
            current,
            artifact.time_origin_ns,
            now_ns,
            &config.support,
            config.maximum_market_age_ns,
        )?;
        if received.time < model_time {
            return Err("recovery target precedes retained model time".into());
        }
        let mut conditioned = current.clone();
        conditioned.continuous_state = Some(information.clone());
        conditioned.continuous_time = Some(model_time);
        conditioned.continuous_flow = Some(active_flow.clone());
        if received.time > model_time {
            let (next, log_likelihood) = artifact.propagation_model().receive(
                &information,
                &active_flow,
                model_time,
                received.time,
                None,
                &config.support.propagation(),
            )?;
            if !log_likelihood.is_finite() {
                return Err("nonfinite recovery survival likelihood".into());
            }
            information = next;
            model_time = received.time;
        }
        information = artifact.condition(&conditioned, &information, &received)?;
        artifact.dense_value()?.domain.weights(&information)?;
        artifact.check_received(&conditioned, &information, &received)?;
        risk_resources = artifact
            .model
            .risk_budgets
            .iter()
            .map(|budget| information.coordinates[budget.axis])
            .collect();
        let execution_signature = artifact.execution_signature(current)?;
        let filtered_sources = mm_core::engine::FilteredSources {
            core_sequence: current.sequence,
            source_sequences: current.source_sequences.clone(),
            public_sources: current.public_sources.clone(),
        };
        engine.apply(Event::ReactivateContinuous {
            artifact_sha256: retained.artifact_sha256,
            information: Box::new(information),
            joint: None,
            model_time,
            batch_time,
            filtered_sources: Box::new(filtered_sources),
            risk_resources,
            likelihood,
            active_flow,
            execution_signature,
            now_ns,
        })?;
        Ok(true)
    }

    fn reactivate_joint(
        &self,
        engine: &mut Engine,
        retained: &mm_core::engine::RetainedContinuous,
        config: &ModelIngress,
        now_ns: u64,
    ) -> Result<bool> {
        let filtered = retained
            .filtered_sources
            .as_ref()
            .ok_or("joint recovery lacks watermark")?;
        let original = retained
            .joint
            .clone()
            .ok_or("joint recovery lost latent delivery state")?;
        let mut scratch: Option<mm_core::engine::State> = None;
        let base = engine.visit_state_history_after(
            filtered.core_sequence,
            |_, before, event, after| {
                let mut context = after.clone();
                let (posterior, information, time, flow, likelihood, batch_time) = match &scratch {
                    Some(old) => (
                        old.continuous_joint.clone(),
                        old.continuous_state.clone(),
                        old.continuous_time,
                        old.continuous_flow.clone(),
                        old.continuous_likelihood.clone(),
                        old.continuous_batch_time,
                    ),
                    None => (
                        Some(original.clone()),
                        Some(retained.information.clone()),
                        Some(retained.model_time),
                        retained.active_flow.clone(),
                        retained.likelihood.clone(),
                        retained.batch_time,
                    ),
                };
                context.continuous_joint = posterior;
                context.continuous_state = information;
                context.continuous_time = time;
                context.continuous_flow = flow;
                context.continuous_likelihood = likelihood;
                context.continuous_batch_time = batch_time;
                context.model_unavailable = None;
                context.model_fault = None;
                context.retained_continuous = None;
                match event {
                    Event::EvidenceApplied {
                        frame,
                        joint: Some(input),
                        ..
                    } => {
                        context.apply_joint_evidence(input, frame.receive_ns)?;
                    }
                    Event::EvidenceApplied {
                        frame, joint: None, ..
                    }
                    | Event::EvidenceFrame(frame) => {
                        if !frame.facts.iter().all(|f| {
                            matches!(
                                f,
                                mm_core::input::Fact::PublicObservation(_)
                                    | mm_core::input::Fact::AuthorityObservation(_)
                            )
                        }) {
                            let mut content = observation::content(before, &frame.facts)?;
                            if frame.source.starts_with("private/") {
                                content.kinds = if content.kinds.is_empty() {
                                    frame.source.clone()
                                } else {
                                    format!("{}+{}", frame.source, content.kinds)
                                };
                            }
                            let signature = config.observation_schema.signature(&content);
                            let input = self.joint_frame(before, frame, Some(&signature))?;
                            context.apply_joint_evidence(&input, frame.receive_ns)?;
                        }
                    }
                    Event::JointEvidence {
                        observation,
                        now_ns,
                    } => context.apply_joint_evidence(observation, *now_ns)?,
                    Event::ContinuousDecision { .. } => {
                        // A same-release recorded command already contains the
                        // exact bound physical branch transformation.
                        context.continuous_joint = after.continuous_joint.clone();
                        context.continuous_state = after.continuous_state.clone();
                        context.continuous_time = after.continuous_time;
                        context.continuous_flow = after.continuous_flow.clone();
                        if context.continuous_joint.is_none() {
                            return Err("historical action loses joint state".into());
                        }
                    }
                    _ => {}
                }
                scratch = Some(context);
                Ok(())
            },
        )?;
        if mm_core::joint::controller::fingerprint(&base.continuous_joint)?
            != mm_core::joint::controller::fingerprint(&Some(original.clone()))?
        {
            return Err("joint recovery watermark does not name retained posterior".into());
        }
        let mut context = engine.state().clone();
        if let Some(filter) = scratch {
            context.continuous_joint = filter.continuous_joint;
            context.continuous_state = filter.continuous_state;
            context.continuous_time = filter.continuous_time;
            context.continuous_flow = filter.continuous_flow;
            context.continuous_likelihood = filter.continuous_likelihood;
            context.continuous_batch_time = filter.continuous_batch_time;
        } else {
            context.continuous_joint = Some(original);
            context.continuous_state = Some(retained.information.clone());
            context.continuous_time = Some(retained.model_time);
            context.continuous_flow = retained.active_flow.clone();
        }
        context.model_unavailable = None;
        context.model_fault = None;
        context.retained_continuous = None;
        if context.continuous_time.is_some_and(|t| {
            context
                .continuous
                .as_ref()
                .is_some_and(|artifact| artifact.model_time(now_ns).is_ok_and(|now| t < now))
        }) {
            let coverage_complete = context.system_health.as_ref().is_some_and(|h| {
                h.book.is_healthy(now_ns)
                    && h.trade.is_healthy(now_ns)
                    && (self.decision_shadow || h.private.is_healthy(now_ns))
            });
            context.apply_joint_evidence(
                &mm_core::input::JointFrame {
                    observation: mm_core::joint::belief_qvi::JointObservation::NoMessage {
                        receive_ns: now_ns,
                        coverage_complete,
                    },
                    flow_id: context
                        .continuous_flow
                        .clone()
                        .ok_or("recovery flow missing")?,
                    support: config.support.clone(),
                    maximum_market_age_ns: config.maximum_market_age_ns,
                },
                now_ns,
            )?;
        }
        let artifact = context
            .continuous
            .clone()
            .ok_or("recovery artifact absent")?;
        let information = context
            .continuous_state
            .clone()
            .ok_or("recovery information absent")?;
        let resources = artifact
            .model
            .risk_budgets
            .iter()
            .map(|b| information.coordinates[b.axis])
            .collect();
        let current = engine.state();
        engine.apply(Event::ReactivateContinuous {
            artifact_sha256: retained.artifact_sha256.clone(),
            information: Box::new(information),
            joint: context.continuous_joint.map(Box::new),
            model_time: context.continuous_time.ok_or("recovery time absent")?,
            batch_time: context.continuous_batch_time,
            filtered_sources: Box::new(mm_core::engine::FilteredSources {
                core_sequence: current.sequence,
                source_sequences: current.source_sequences.clone(),
                public_sources: current.public_sources.clone(),
            }),
            risk_resources: resources,
            likelihood: context.continuous_likelihood,
            active_flow: context.continuous_flow.ok_or("recovery flow absent")?,
            execution_signature: artifact.execution_signature(current)?,
            now_ns,
        })?;
        Ok(true)
    }

    pub fn recover(
        &self,
        engine: &mut Engine,
        coverage: crate::reconcile::Coverage,
        orders: &[crate::private::Order],
    ) -> Result<mm_core::recovery::Report> {
        let snapshot = crate::reconcile::snapshot(&self.binding, engine.state(), coverage, orders)?;
        let completed_ns = snapshot.completed_ns;
        self.binding.bind_engine(engine)?;
        engine.apply(Event::Reconciliation(Box::new(snapshot)))?;
        let report = engine
            .state()
            .recovery
            .clone()
            .ok_or("recovery report missing")?;
        if report.issues.is_empty() {
            for reason in self.reconcile_clears() {
                if engine.state().halted.contains(reason) {
                    engine.apply(Event::ClearTrip {
                        reason: reason.into(),
                        reconciliation_hash: report.snapshot_hash.clone(),
                    })?;
                }
            }
            self.reactivate_retained(engine, completed_ns)?;
        }
        Ok(report)
    }
    /// Confirm an order from a query begun after the durable attempt. The
    /// query-start time proves causal freshness; the separate receive time is
    /// when the returned evidence actually became available to Core.
    pub fn confirm_order(
        &mut self,
        engine: &mut Engine,
        command_id: u64,
        raw_status: &[u8],
        query_started_ns: u64,
        receive_ns: u64,
    ) -> Result<()> {
        self.binding.check_state(engine.state())?;
        // Reject impossible response timing before applying the receipt. The
        // query start proves freshness relative to the attempted command;
        // receipt arrival must also be causal and monotone relative to Core.
        if receive_ns < query_started_ns || receive_ns < engine.state().clock_ns {
            return Err("order status receipt has backward or impossible time".into());
        }
        self.binding.bind_engine(engine)?;
        // Preserve exact query bytes durably before parsing or deriving any
        // order facts, including responses that cannot resolve the command.
        engine.apply(Event::OrderQueryResponse {
            command_id,
            receive_ns,
            payload: raw_status.to_vec(),
        })?;
        let orders = crate::reconcile::order_status(&self.binding, raw_status)?;
        let mut receipt = None;
        for order in &orders {
            if let Ok(r) = crate::reconcile::receipt(
                &self.binding,
                engine.state(),
                command_id,
                order,
                query_started_ns,
            ) {
                if receipt.is_some() {
                    return Err("ambiguous duplicate order evidence".into());
                }
                receipt = Some(r);
            }
        }
        let receipt = receipt.ok_or("status does not prove command; UNKNOWN retained")?;
        let facts = if receipt.terminal {
            let intent = &engine.state().commands[&command_id];
            let id = match &intent.command.action {
                Action::Post { key, .. } | Action::Amend { key, .. } | Action::Cancel { key } => {
                    key.id
                }
                Action::Reduce { .. } => command_id,
            };
            let managed = engine
                .state()
                .orders
                .get(&id)
                .ok_or("queried order is not managed")?;
            let status: serde_json::Value =
                serde_json::from_slice(raw_status).map_err(|e| e.to_string())?;
            vec![mm_core::input::Fact::OrderTerminal {
                order: mm_core::joint::market::OrderKey {
                    id,
                    generation: managed.generation,
                },
                total: receipt.total,
                filled: receipt.filled,
                status: status["status"]
                    .as_str()
                    .ok_or("terminal query has no status")?
                    .into(),
                receipt: Some(receipt),
            }]
        } else {
            vec![mm_core::input::Fact::Receipt(receipt)]
        };
        let source = "private/order-query";
        let sequence = engine
            .state()
            .source_sequences
            .get(source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("order query sequence overflow")
            })?;
        self.apply_frame(
            engine,
            Frame {
                epoch: 1,
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source: source.into(),
                sequence,
                receive_ns,
                wall_time_ns: 0,
                exchange_time_ns: None,
                evidence_hash: crate::hash(raw_status),
                facts,
                delivered: None,
                continuous: None,
            },
            receive_ns,
            false,
        )?;
        self.refresh_health(engine, receive_ns)?;
        Ok(())
    }
    /// Apply the complete response to an already attempted durable order
    /// command using the same Binance outcome classifier as the live writer.
    /// An unclassified response leaves the command UNKNOWN and retains risk.
    pub fn order_response(
        &self,
        engine: &mut Engine,
        command_id: u64,
        response: &crate::rest::Response,
    ) -> Result<Option<String>> {
        self.binding.bind_engine(engine)?;
        let intent = engine
            .state()
            .commands
            .get(&command_id)
            .ok_or("response for missing durable command")?;
        if !matches!(
            intent.status,
            mm_core::engine::CommandStatus::Attempted | mm_core::engine::CommandStatus::Unknown
        ) {
            return Err("response without durable write attempt".into());
        }
        let payload = serde_json::to_vec(response).map_err(|error| error.to_string())?;
        let evidence_hash = crate::hash(&payload);
        engine.apply(Event::TransportResponse {
            command_id,
            payload,
        })?;
        Self::suspend_query_model(
            engine,
            "order response lacks a durable joint receipt observation",
        )?;
        let uncertainty =
            crate::execution::settle(engine, &self.binding, command_id, response, &evidence_hash);
        if uncertainty.is_some()
            && engine.state().commands[&command_id].status
                == mm_core::engine::CommandStatus::Attempted
        {
            engine.apply(Event::Timeout { command_id })?;
        }
        Ok(uncertainty)
    }
    /// Executes at most one already-authorized core task. Caller refreshes
    /// account/model evidence for returned Reconcile/Refresh/Decide work.
    pub fn step(
        &self,
        engine: &mut Engine,
        client: &Client,
        credentials: &Credentials,
        options: DispatchOptions<'_>,
        clock: &mut impl MonotonicClock,
    ) -> Result<Step> {
        self.binding.bind_engine(engine)?;
        let now = clock.now_ns()?;
        let next_id = engine
            .state()
            .commands
            .keys()
            .next_back()
            .copied()
            .unwrap_or(0)
            .checked_add(1)
            .ok_or("command id overflow")?;
        let safety_command = engine
            .state()
            .commands
            .keys()
            .copied()
            .find(|id| engine.state().safety_sendable(*id, now));
        let work = if let Some(command_id) = safety_command {
            Work::Submit { command_id }
        } else {
            engine.next_work(now, next_id)?
        };
        match work {
            Work::Submit { command_id } => {
                let mut receipt_observed = false;
                let outcome = crate::execution::dispatch_with_observer(
                    engine,
                    &self.binding,
                    command_id,
                    client,
                    credentials,
                    options,
                    clock,
                    |_| {
                        receipt_observed = true;
                    },
                )?;
                if receipt_observed {
                    Self::suspend_query_model(
                        engine,
                        "order response lacks a durable joint receipt observation",
                    )?;
                }
                Ok(Step::Sent(outcome))
            }
            Work::RenewDeadman => {
                let id = engine
                    .state()
                    .last_service_id
                    .checked_add(1)
                    .ok_or("service id overflow")?;
                crate::service::renew_deadman(
                    engine,
                    &self.binding,
                    id,
                    client,
                    credentials,
                    options,
                    clock,
                )?;
                Ok(Step::Progress)
            }
            Work::CancelAllVenue { algo } => {
                let id = engine
                    .state()
                    .last_service_id
                    .checked_add(1)
                    .ok_or("service id overflow")?;
                crate::service::sweep_venue(
                    engine,
                    &self.binding,
                    id,
                    algo,
                    client,
                    credentials,
                    options,
                    clock,
                )?;
                Ok(Step::Progress)
            }
            Work::ExpireUnsent { at_ns } => {
                engine.apply(Event::ExpireUnsent { now_ns: at_ns })?;
                Ok(Step::Progress)
            }
            Work::Withdraw { command_id } => {
                engine.apply(Event::WithdrawUnsent {
                    command_id,
                    now_ns: now,
                })?;
                Ok(Step::Progress)
            }
            Work::Emergency { ref plan, ref exit } if !plan.commands.is_empty() => {
                let lifetime = options
                    .maximum_admission_ns
                    .checked_mul(3)
                    .ok_or("emergency lifetime overflow")?;
                engine.apply(Event::SafeExit {
                    exit: exit.clone(),
                    plan: plan.clone(),
                    now_ns: now,
                    expires_ns: now
                        .checked_add(lifetime)
                        .ok_or("emergency deadline overflow")?,
                })?;
                Ok(Step::Progress)
            }
            Work::FinishSession => {
                engine.apply(Event::CompleteSession)?;
                Ok(Step::Progress)
            }
            other => Ok(Step::NeedsEvidence(other)),
        }
    }
}

/// A Binance GTX amendment that would cross cancels the existing order while
/// rejecting the amendment. Correlate that side effect only when the private
/// cancellation exactly describes the pre-amend order and all its executions
/// are already in Core; otherwise leave the command unresolved for recovery.
fn correlated_cancelled_amendment(
    binding: &Binding,
    state: &mm_core::engine::State,
    receive_ns: u64,
    evidence: &private::PrivateEvidence,
) -> Result<Option<(u64, i64, i64)>> {
    let raw = evidence.raw.get("data").unwrap_or(&evidence.raw);
    let update = &raw["o"];
    if raw["e"] != "ORDER_TRADE_UPDATE"
        || update["x"] != "CANCELED"
        || update["X"] != "CANCELED"
        || evidence.orders.len() != 1
    {
        return Ok(None);
    }
    let Some(client_id) = evidence.orders[0].client_id.as_deref() else {
        return Ok(None);
    };
    let Ok(order_id) = binding.order_id(client_id) else {
        return Ok(None);
    };
    let Some(order) = state.orders.get(&order_id) else {
        return Ok(None);
    };
    let observed = &evidence.orders[0];
    if !observed.terminal
        || observed.symbol != binding.contract.identity.instrument
        || observed.side != order.order.side
        || observed.total != order.order.total
        || observed.filled != order.order.filled
    {
        return Ok(None);
    }
    let lot = binding.contract.units().lot;
    let tick = binding.contract.units().tick;
    let mut match_command = None;
    for (&command_id, intent) in &state.commands {
        if !matches!(
            intent.status,
            CommandStatus::Attempted | CommandStatus::Unknown
        ) || intent.request_serial.is_none()
            || receive_ns < intent.created_ns
            || intent
                .attempted_ns
                .is_none_or(|attempted| receive_ns < attempted)
        {
            continue;
        }
        let Action::Amend {
            key,
            new_generation,
            price,
            total_lots,
        } = &intent.command.action
        else {
            continue;
        };
        if key.id != order_id || key.generation != order.generation {
            continue;
        }
        let requested_total = total_lots
            .checked_mul(lot)
            .ok_or("amend cancellation quantity overflow")?;
        let requested_price = price
            .checked_mul(tick)
            .ok_or("amend cancellation price overflow")?;
        let pending_matches = matches!(
            order.order.pending,
            Pending::Amend { new_total } | Pending::UnknownAmend { new_total }
                if new_total == requested_total
        );
        if !pending_matches
            || *new_generation
                != order
                    .generation
                    .checked_add(1)
                    .ok_or("order generation overflow")?
            || intent.previous_price.is_none()
            || observed.price != intent.previous_price
            || (requested_total == order.order.total
                && Some(requested_price) == intent.previous_price)
        {
            continue;
        }
        if match_command.is_some() {
            return Ok(None);
        }
        match_command = Some((command_id, order.order.total, order.order.filled));
    }
    Ok(match_command)
}

#[derive(Debug, Serialize)]
pub enum Step {
    Progress,
    Sent(Outcome),
    NeedsEvidence(Work),
}

#[cfg(test)]
mod health_replay_tests {
    //! Derived feed health is not logged once per public frame. The kernel
    //! refreshes it from each public frame (`public_transport`); the session
    //! still logs `HealthSystem` whenever its own derivation differs. Live
    //! and replayed states must equal those of the per-frame log.
    use super::*;
    use crate::daemon::ConfigFile;

    const SNAPSHOT: &str =
        r#"{"lastUpdateId":1000,"bids":[["50000.0","1.000"]],"asks":[["50010.0","1.000"]]}"#;
    const TRADE: &str = r#"{"e":"aggTrade","s":"BTCUSDC","a":1,"p":"50000.0","q":"0.001","f":1,"l":1,"T":1612269825817,"E":1612269825817,"m":false}"#;
    const TICKER: &str = r#"{"e":"markPriceUpdate","s":"BTCUSDC","p":"50005.0","i":"50005.0","r":"0.00010000","T":1612269825817,"E":1612269825817}"#;
    const MS: u64 = 1_000_000;

    fn delta(i: u64) -> String {
        serde_json::json!({"e":"depthUpdate","s":"BTCUSDC","U":999+i,"u":1000+i,"pu":999+i,
            "b":[["50000.0",format!("{}.000", i)]],"a":[],"E":1612269825817u64 + i,"T":1612269825817u64 + i})
        .to_string()
    }

    enum Step {
        Public(String, u64),
        Heartbeat(u64),
        Tick(u64),
    }

    fn script() -> Vec<Step> {
        let mut steps = vec![Step::Tick(1), Step::Public(SNAPSHOT.into(), 2 * MS)];
        let mut t = 3 * MS;
        for i in 1..=40 {
            steps.push(Step::Public(delta(i), t));
            if i == 10 {
                steps.push(Step::Public(TRADE.into(), t + 1));
            }
            if i == 20 {
                steps.push(Step::Public(TICKER.into(), t + 1));
                steps.push(Step::Heartbeat(t + 2));
            }
            if i.is_multiple_of(15) {
                // Quiet market: every feed goes stale, then recovers.
                t += 1_500 * MS;
                steps.push(Step::Tick(t));
            }
            t += MS;
        }
        steps.push(Step::Tick(t + 5_000 * MS));
        steps
    }

    fn comparable(state: &mm_core::engine::State) -> serde_json::Value {
        let mut v = serde_json::to_value(state).unwrap();
        v.as_object_mut().unwrap().remove("sequence");
        v
    }

    fn health_records(path: &std::path::Path) -> usize {
        mm_core::journal::Journal::read(path, 1 << 22)
            .unwrap()
            .iter()
            .filter(|r| r.payload.get("HealthSystem").is_some())
            .count()
    }

    #[test]
    fn health_logged_on_change_replays_to_the_per_frame_state() {
        let config: ConfigFile = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let run = |name: &str, kernel_health: bool| {
            let path = dir.path().join(name);
            let mut engine =
                Engine::create(&path, config.core.clone(), config.maximum_record_bytes).unwrap();
            config.binding.bind_engine(&mut engine).unwrap();
            let mut session = Session::new(config.binding.clone(), &engine).unwrap();
            session.kernel_health = kernel_health;
            let mut states = Vec::new();
            for step in script() {
                match step {
                    Step::Public(raw, t) => {
                        session
                            .public_at(&mut engine, raw.as_bytes(), t, t + 100)
                            .unwrap();
                    }
                    Step::Heartbeat(t) => {
                        session
                            .transport_at(&mut engine, false, t, t + 100)
                            .unwrap();
                    }
                    Step::Tick(t) => session.tick_model(&mut engine, t).unwrap(),
                }
                states.push(comparable(engine.state()));
            }
            (path, engine, states)
        };
        let (per_frame_path, per_frame, per_frame_states) = run("per-frame.wal", false);
        let (path, engine, states) = run("on-change.wal", true);
        for (i, (a, b)) in states.iter().zip(&per_frame_states).enumerate() {
            assert_eq!(a, b, "live state differs after step {i}");
        }
        let logged = health_records(&path);
        let per_frame_logged = health_records(&per_frame_path);
        assert!(
            logged * 4 < per_frame_logged,
            "health logged {logged} times, per frame {per_frame_logged}"
        );
        drop((engine, per_frame));
        let replayed = Engine::resume(&path, config.maximum_record_bytes).unwrap();
        let replayed_per_frame =
            Engine::resume(&per_frame_path, config.maximum_record_bytes).unwrap();
        assert_eq!(
            comparable(replayed.state()),
            comparable(replayed_per_frame.state())
        );
        assert_eq!(
            replayed.state().system_health,
            serde_json::from_value(states.last().unwrap()["system_health"].clone()).unwrap()
        );
    }
}

#[cfg(test)]
mod reconcile_clear_tests {
    use super::*;
    use crate::daemon::ConfigFile;

    /// The server clock halt is cleared by a complete reconciliation only
    /// in a run that turned the clearing on (one whose startup measurement
    /// passed and that did not latch the halt itself); never by default.
    #[test]
    fn the_clock_halt_is_cleared_only_where_the_driver_allows_it() {
        let config: ConfigFile = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::create(
            &dir.path().join("core.wal"),
            config.core.clone(),
            config.maximum_record_bytes,
        )
        .unwrap();
        config.binding.bind_engine(&mut engine).unwrap();
        let mut session = Session::new(config.binding.clone(), &engine).unwrap();
        let clock = crate::clock_check::SERVER_CLOCK_HALT;
        assert!(!session.reconcile_clears().contains(&clock));
        assert!(
            !session
                .reconcile_clears()
                .contains(&mm_core::engine::SHUTDOWN_HALT)
        );
        session.set_clear_clock_halt_on_reconcile(true);
        assert!(session.reconcile_clears().contains(&clock));
        session.set_clear_clock_halt_on_reconcile(false);
        assert!(!session.reconcile_clears().contains(&clock));
        assert!(
            session
                .reconcile_clears()
                .contains(&"private_connection_lost")
        );
    }
}

#[cfg(test)]
mod official_validity_tests {
    use super::*;
    use crate::daemon::ConfigFile;

    #[test]
    fn time_response_preserves_rules_limits_and_unknown_ttl_stays_unknown() {
        // Existing documented protocol fixture only; no account or venue IO.
        let raw = include_str!("../tests/fixtures/binance/exchangeInfo.json")
            .replace("BLZUSDT", "BTCUSDC")
            .replace("\"USDT\"", "\"USDC\"");
        let spec = crate::protocol::metadata::compile(raw.as_bytes(), "BTCUSDC", 1).unwrap();
        let mut config: ConfigFile = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        config.binding.contract.limits = spec.rules;
        config.binding.contract.market_limits = None;
        config.binding.contract.price_band = spec.percent_price;
        config.core.contract = config.binding.contract.clone();
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::create(
            &dir.path().join("core.wal"),
            config.core.clone(),
            config.maximum_record_bytes,
        )
        .unwrap();
        config.binding.bind_engine(&mut engine).unwrap();
        let mut session = Session::new(config.binding.clone(), &engine).unwrap();
        session
            .official_at_with_validity(
                &mut engine,
                "/fapi/v1/exchangeInfo",
                raw.as_bytes(),
                10,
                None,
                None,
                Some(20),
            )
            .unwrap();
        let before = engine.state().authority_sources["/fapi/v1/exchangeInfo"].clone();
        assert_eq!(before.valid_until_ns, Some(20));
        assert_eq!(before.rate_limits["x-mbx-used-weight-1m"].capacity, 2400);
        session
            .official_at_with_validity(
                &mut engine,
                "/fapi/v1/time",
                br#"{"serverTime":1}"#,
                11,
                None,
                Some((-1, 1)),
                Some(21),
            )
            .unwrap();
        assert_eq!(
            serde_json::to_value(&engine.state().authority_sources["/fapi/v1/exchangeInfo"])
                .unwrap(),
            serde_json::to_value(&before).unwrap(),
        );
        assert!(
            engine.state().authority_sources["/fapi/v1/time"]
                .rate_limits
                .is_empty()
        );
        session
            .official_at_with_validity(
                &mut engine,
                "/fapi/v1/exchangeInfo",
                raw.as_bytes(),
                12,
                None,
                None,
                None,
            )
            .unwrap();
        assert_eq!(
            engine.state().authority_sources["/fapi/v1/exchangeInfo"].valid_until_ns,
            None
        );
        assert!(
            session
                .official_at_with_validity(
                    &mut engine,
                    "/fapi/v1/exchangeInfo",
                    raw.as_bytes(),
                    13,
                    None,
                    None,
                    Some(13),
                )
                .is_err()
        );
        assert!(engine.state().halted.contains("exchange_rules_changed"));
    }
}

#[cfg(test)]
mod recovery_continuity_tests {
    use super::*;
    use crate::daemon::ConfigFile;

    fn fixture() -> (tempfile::TempDir, Engine, Session) {
        let config: ConfigFile = serde_json::from_str(include_str!(
            "../../../tests/fixtures/binance-core-config.json"
        ))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::create(
            &dir.path().join("core.wal"),
            config.core,
            config.maximum_record_bytes,
        )
        .unwrap();
        config.binding.bind_engine(&mut engine).unwrap();
        let session = Session::new(config.binding, &engine).unwrap();
        (dir, engine, session)
    }

    fn snapshot(sequence: u64, receive_ns: u64) -> Event {
        Event::BookSnapshot(mm_core::facts::Snapshot {
            epoch: sequence,
            sequence,
            receive_ns,
            bids: vec![mm_core::facts::Level {
                price: 100,
                quantity: 1,
            }],
            asks: vec![mm_core::facts::Level {
                price: 105,
                quantity: 1,
            }],
            coverage: mm_core::facts::Coverage {
                bid_floor: 100,
                ask_ceiling: 105,
            },
        })
    }

    #[test]
    fn cancelled_amendment_uses_previous_terms_and_client_identity() {
        use mm_core::{
            engine::{Intent, ManagedOrder},
            joint::{control::Command, market::OrderKey},
            orders::Order,
        };
        let (_dir, engine, mut session) = fixture();
        let mut state = engine.state().clone();
        state.clock_ns = 100;
        let mut order = Order::new(1, 3).unwrap();
        order.reconcile(3, 0, false).unwrap();
        order.begin(Pending::Amend { new_total: 3 }).unwrap();
        state.orders.insert(
            7,
            ManagedOrder {
                order,
                generation: 1,
                price: 1_000_005,
                reduce_only: false,
            },
        );
        state.commands.insert(
            8,
            Intent {
                decision_certificate: None,
                command: Command {
                    id: 8,
                    after_ack: vec![],
                    action: Action::Amend {
                        key: OrderKey {
                            id: 7,
                            generation: 1,
                        },
                        new_generation: 2,
                        price: 200_001,
                        total_lots: 3,
                    },
                },
                status: CommandStatus::Attempted,
                created_ns: 1,
                attempted_ns: Some(1),
                expires_ns: 200,
                rule_version: 1,
                account_version: 1,
                resolved_evidence: None,
                receipt: None,
                request_serial: Some(1),
                previous_price: Some(1_000_000),
            },
        );
        let raw = serde_json::json!({"e":"ORDER_TRADE_UPDATE", "o": {
            "s":"BTCUSDC", "c": session.binding.client_id(7).unwrap(),
            "i":9876543, "ps":"BOTH", "S":"BUY", "p":"100000.0",
            "q":"0.003", "z":"0", "X":"CANCELED", "x":"CANCELED",
            "l":"0", "L":"0", "t":0, "T":1
        }});
        let evidence =
            private::decode(&session.binding, &serde_json::to_vec(&raw).unwrap()).unwrap();
        let (facts, external) = session.private_facts(&state, &evidence, 10).unwrap();
        assert_eq!(external, 0);
        assert_eq!(facts.len(), 1);
        let mm_core::input::Fact::OrderTerminal {
            receipt: Some(receipt),
            ..
        } = &facts[0]
        else {
            panic!("amend rejection and cancellation must share one canonical terminal");
        };
        assert_eq!(receipt.command_id, 8);
        assert_eq!(receipt.outcome, ReceiptOutcome::AmendCancelled);
        assert!(receipt.terminal);
        assert_eq!((receipt.total, receipt.filled), (3, 0));
        // The exchange order id is independent of the stable local client id.
        // A different old price or an event predating the intent is not proof.
        let mut different = evidence.clone();
        different.orders[0].price = Some(1_000_005);
        assert!(
            correlated_cancelled_amendment(&session.binding, &state, 10, &different)
                .unwrap()
                .is_none()
        );
        assert!(
            correlated_cancelled_amendment(&session.binding, &state, 0, &evidence)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn private_terminal_retains_last_fill_and_correlates_delayed_receipt() {
        use mm_core::{
            engine::{Intent, ManagedOrder},
            joint::{control::Command, market::OrderKey},
            orders::Order,
        };
        for (quantity, status) in [(1, "EXPIRED"), (3, "FILLED"), (0, "REJECTED")] {
            let (_dir, engine, mut session) = fixture();
            let mut state = engine.state().clone();
            state.clock_ns = 100;
            state.orders.insert(
                7,
                ManagedOrder {
                    order: Order::new(1, 3).unwrap(),
                    generation: 1,
                    price: 1_000_000,
                    reduce_only: true,
                },
            );
            state.commands.insert(
                7,
                Intent {
                    decision_certificate: None,
                    command: Command {
                        id: 7,
                        after_ack: vec![],
                        action: Action::Reduce {
                            side: 1,
                            lots: 3,
                            limit: Some(200_000),
                        },
                    },
                    status: CommandStatus::Attempted,
                    created_ns: 1,
                    attempted_ns: Some(1),
                    expires_ns: 200,
                    rule_version: 1,
                    account_version: 1,
                    resolved_evidence: None,
                    receipt: None,
                    request_serial: Some(1),
                    previous_price: None,
                },
            );
            let raw = serde_json::json!({"e":"ORDER_TRADE_UPDATE", "o": {
                "s":"BTCUSDC", "c": session.binding.client_id(7).unwrap(),
                "i":9876543, "ps":"BOTH", "S":"BUY", "p":"100000.0",
                "q":"0.003", "z":format!("0.00{quantity}"), "X":status,
                "x":if quantity>0 {"TRADE"} else {"REJECTED"},
                "l":format!("0.00{quantity}"), "L":"100000.0", "t":11,
                "N":"USDC", "n":"0.0002", "T":1
            }});
            let evidence =
                private::decode(&session.binding, &serde_json::to_vec(&raw).unwrap()).unwrap();
            let (facts, external) = session.private_facts(&state, &evidence, 10).unwrap();
            assert_eq!(external, 0);
            assert_eq!(facts.len(), if quantity > 0 { 2 } else { 1 });
            if quantity > 0 {
                assert!(
                    matches!(&facts[0], mm_core::input::Fact::Fill { trade, .. } if trade.quantity == quantity)
                );
            }
            let mm_core::input::Fact::OrderTerminal {
                order,
                total,
                filled,
                status: actual,
                receipt,
            } = facts.last().unwrap()
            else {
                panic!("terminal must share the last fill's canonical frame");
            };
            assert_eq!(
                *order,
                OrderKey {
                    id: 7,
                    generation: 1
                }
            );
            assert_eq!((*total, *filled, actual.as_str()), (3, quantity, status));
            let receipt = receipt
                .as_ref()
                .expect("intervening public clock must not discard private command evidence");
            assert_eq!(receipt.evidence, evidence.evidence_hash);
            assert_eq!(
                receipt.outcome,
                if status == "REJECTED" {
                    ReceiptOutcome::Rejected
                } else {
                    ReceiptOutcome::Accepted
                }
            );
            assert!(receipt.terminal);
            assert!(
                crate::reconcile::receipt(&session.binding, &state, 7, &evidence.orders[0], 10)
                    .is_ok()
            );
            assert!(
                crate::reconcile::receipt(&session.binding, &state, 7, &evidence.orders[0], 0)
                    .is_err()
            );
        }
    }

    #[test]
    fn delayed_terminal_query_is_durable_without_fabricating_missing_fills() {
        use mm_core::{
            engine::{Intent, ManagedOrder},
            joint::control::Command,
            orders::Order,
            request_budget::{CounterSnapshot, Purpose, TimeRange},
        };
        let (dir, mut engine, mut session) = fixture();
        let pin = engine.checkpoint().unwrap();
        let checkpoint = mm_core::checkpoint::load_checked(&pin.path).unwrap();
        let mut state = engine.state().clone();
        let time = TimeRange {
            lower_ms: 1,
            upper_ms: 1,
        };
        state
            .requests
            .budget
            .reconcile(
                time,
                &[CounterSnapshot {
                    dimension: "account".into(),
                    window_start_ms: 0,
                    used: 0,
                }],
            )
            .unwrap();
        let serial = state
            .requests
            .budget
            .reserve(
                "core/7",
                1,
                BTreeMap::from([("account".into(), 1)]),
                time,
                Purpose::Safety,
            )
            .unwrap();
        state
            .requests
            .budget
            .begin_attempt("core/7", 1, serial, time)
            .unwrap();
        state.orders.insert(
            7,
            ManagedOrder {
                order: Order::new(1, 3).unwrap(),
                generation: 1,
                price: 1_000_000,
                reduce_only: true,
            },
        );
        state.commands.insert(
            7,
            Intent {
                decision_certificate: None,
                command: Command {
                    id: 7,
                    after_ack: vec![],
                    action: Action::Reduce {
                        side: 1,
                        lots: 3,
                        limit: Some(200_000),
                    },
                },
                status: CommandStatus::Attempted,
                created_ns: 1,
                attempted_ns: Some(5),
                expires_ns: 200,
                rule_version: 1,
                account_version: 1,
                resolved_evidence: None,
                receipt: None,
                request_serial: Some(serial),
                previous_price: None,
            },
        );
        let bytes =
            mm_core::checkpoint::encode(&state, pin.sequence, checkpoint.chain_hash().unwrap())
                .unwrap();
        drop(engine);
        std::fs::write(&pin.path, bytes).unwrap();
        let path = dir.path().join("core.wal");
        let mut engine = Engine::resume(&path, 1 << 22).unwrap();
        let raw = serde_json::to_vec(&serde_json::json!({
            "symbol":"BTCUSDC", "clientOrderId":session.binding.client_id(7).unwrap(),
            "orderId":9876543, "positionSide":"BOTH", "side":"BUY",
            "price":"100000.0", "origQty":"0.003", "executedQty":"0.002", "status":"EXPIRED"
        }))
        .unwrap();
        session
            .confirm_order(&mut engine, 7, &raw, 10, 100)
            .unwrap();
        assert_eq!(engine.state().clock_ns, 100);
        assert_eq!(engine.state().ledger.position, 0);
        assert_eq!(engine.state().terminal_reports[&7].filled, 2);
        assert!(!engine.state().orders[&7].order.terminal);
        assert_eq!(engine.state().orders[&7].order.remaining_bound(), 3);
        assert_eq!(engine.state().commands[&7].status, CommandStatus::Unknown);
        assert_eq!(engine.state().commands[&7].attempted_ns, Some(5));
        for id in [11, 12] {
            engine
                .apply(Event::Fill {
                    order_id: 7,
                    trade: mm_core::ledger::Trade {
                        symbol: "BTCUSDC".into(),
                        id,
                        side: 1,
                        quantity: 1,
                        price: 1_000_000,
                        fee: Some(0),
                        fee_residual: 0,
                    },
                })
                .unwrap();
        }
        assert_eq!(engine.state().ledger.position, 2);
        assert!(engine.state().orders[&7].order.terminal);
        assert_eq!(engine.state().commands[&7].status, CommandStatus::Confirmed);
        drop(engine);
        let recovered = Engine::resume(&path, 1 << 22).unwrap();
        assert_eq!(recovered.state().ledger.position, 2);
        assert!(recovered.state().orders[&7].order.terminal);
        assert_eq!(recovered.state().commands[&7].attempted_ns, Some(5));
    }

    #[test]
    fn uninterrupted_canonical_suffix_passes_read_only_recovery_audit() {
        let (_dir, mut engine, mut session) = fixture();
        session.public(&mut engine,
            br#"{"lastUpdateId":1000,"bids":[["50000.0","1.000"]],"asks":[["50010.0","1.000"]]}"#,
            1_000_000).unwrap();
        session.public(&mut engine,
            br#"{"e":"depthUpdate","s":"BTCUSDC","U":1000,"u":1001,"pu":1000,"b":[["50000.0","2.000"]],"a":[],"E":1612269825817,"T":1612269825817}"#,
            2_000_000).unwrap();
        let base = engine.state().sequence;
        session.public(&mut engine,
            br#"{"e":"aggTrade","s":"BTCUSDC","a":1,"p":"50000.0","q":"0.001","f":1,"l":1,"T":1612269825818,"E":1612269825818,"m":false}"#,
            3_000_000).unwrap();
        session.public(&mut engine,
            br#"{"e":"aggTrade","s":"BTCUSDC","a":2,"p":"50000.0","q":"0.001","f":2,"l":2,"T":1612269825819,"E":1612269825819,"m":false}"#,
            4_000_000).unwrap();
        let before = serde_json::to_value(engine.state()).unwrap();
        assert_eq!(
            recovery_history_problem(&mut engine, base, true).unwrap(),
            None
        );
        assert_eq!(serde_json::to_value(engine.state()).unwrap(), before);
    }

    #[test]
    fn restart_cannot_be_erased_by_a_current_healthy_snapshot() {
        let (_dir, mut engine, _session) = fixture();
        engine.apply(snapshot(1, 10)).unwrap();
        let base = engine.state().sequence;
        engine.apply(Event::Restart).unwrap();
        engine.apply(snapshot(2, 20)).unwrap();
        assert!(engine.state().book.invalid.is_none());
        assert!(
            engine
                .state()
                .public_sources
                .values()
                .all(|source| !source.identified_gap())
        );
        let before = serde_json::to_value(engine.state()).unwrap();
        let reason = recovery_history_problem(&mut engine, base, false)
            .unwrap()
            .unwrap();
        assert!(reason.contains("restart"));
        assert!(engine.state().model_fault.is_none());
        assert_eq!(serde_json::to_value(engine.state()).unwrap(), before);
    }

    #[test]
    fn repaired_depth_does_not_erase_a_prior_public_or_private_interruption() {
        for event in [
            Event::BookInvalid {
                reason: "public_connection_lost".into(),
            },
            Event::Trip {
                reason: "private_connection_lost".into(),
            },
        ] {
            let (_dir, mut engine, _session) = fixture();
            engine.apply(snapshot(1, 10)).unwrap();
            let base = engine.state().sequence;
            engine.apply(event).unwrap();
            engine.apply(snapshot(2, 20)).unwrap();
            assert!(engine.state().book.invalid.is_none());
            let reason = recovery_history_problem(&mut engine, base, false)
                .unwrap()
                .unwrap();
            assert!(reason.contains("interrupted"));
            assert!(engine.state().model_fault.is_none());
        }
    }

    #[test]
    fn direct_trade_cannot_be_silently_counted_as_filtered_history() {
        let (_dir, mut engine, _session) = fixture();
        engine.apply(snapshot(1, 10)).unwrap();
        let base = engine.state().sequence;
        engine
            .apply(Event::PublicTrade(mm_core::facts::PublicTrade {
                trade_id: 1,
                side: 1,
                price: 101,
                quantity: 1,
                receive_ns: 20,
                trade_ids: Some((1, 1)),
            }))
            .unwrap();
        let reason = recovery_history_problem(&mut engine, base, false)
            .unwrap()
            .unwrap();
        assert!(reason.contains("direct PublicTrade"));
        assert!(engine.state().model_fault.is_none());
    }

    #[test]
    fn queried_cash_and_empty_history_remain_durable_without_notification_likelihood() {
        for cash in [false, true] {
            let (dir, mut engine, mut session) = fixture();
            #[cfg(feature = "offline-tools")]
            session.set_observation_tap(Some(ObservationTap {
                schema: serde_json::from_value(serde_json::json!({
                    "version": "query-audit-check"
                }))
                .unwrap(),
                batches: vec![],
            }));
            let base = engine.state().sequence;
            let original_cash = engine.state().ledger.cash_product_atoms;
            let evidence = private::PrivateEvidence {
                fills: vec![],
                orders: vec![],
                removed: vec![],
                raw: serde_json::json!([]),
                evidence_hash: crate::hash(b"[]"),
            };
            let extra = if cash {
                vec![mm_core::input::Fact::Cash {
                    id: "queried-income-1".into(),
                    delta: 7,
                    residual: 0,
                    capital: false,
                }]
            } else {
                vec![]
            };
            session
                .apply_history(&mut engine, &evidence, extra.clone(), 10)
                .unwrap();
            assert_eq!(engine.state().source_sequences["private/history"].0, 1);
            session
                .apply_history(&mut engine, &evidence, extra, 11)
                .unwrap();
            assert_eq!(engine.state().source_sequences["private/history"].0, 2);
            #[cfg(feature = "offline-tools")]
            {
                let audit = session.take_tapped();
                assert_eq!(audit.len(), 2);
                assert!(audit.iter().all(|batch| batch.training_exclusion.is_some()));
                assert_eq!(audit[0].frame.source, "private/history");
                assert_eq!(audit[0].frame.receive_ns, 10);
                assert_eq!(audit[1].frame.receive_ns, 11);
            }
            assert_eq!(
                engine.state().ledger.cash_product_atoms,
                original_cash + if cash { 7 } else { 0 }
            );
            let reason = recovery_history_problem(&mut engine, base, true)
                .unwrap()
                .unwrap();
            assert!(reason.contains("query observation contract"));
            let rows =
                mm_core::journal::Journal::read(&dir.path().join("core.wal"), 1 << 22).unwrap();
            let frame = rows
                .iter()
                .find_map(|row| row.payload.get("EvidenceApplied"))
                .unwrap();
            assert!(frame["joint"].is_null());
            assert_eq!(frame["frame"]["source"], "private/history");
            assert_eq!(frame["frame"]["receive_ns"], 10);
            assert_eq!(frame["frame"]["evidence_hash"], evidence.evidence_hash);
            assert_eq!(
                frame["frame"]["facts"].as_array().unwrap().len(),
                usize::from(cash)
            );
            assert!(engine.state().continuous_likelihood.is_none());
        }
    }
}
