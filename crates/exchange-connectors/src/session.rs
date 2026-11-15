//! Atomic adapter-to-core ingest and one-step scheduler integration. Model work
//! is returned to the shared controller; the adapter never invents proposals.
use crate::{
    Result,
    auth::Credentials,
    execution::{Binding, DispatchOptions},
    market::MarketAdapter,
    observation_bridge::{self, ModelRecovery, ModelRelease, SupportDomain},
    private::{self, FillRegistry},
    rest::Client,
};
use mm_core::{
    engine::{CommandStatus, Engine, Event, Receipt, Work},
    handoff::{MonotonicClock, Outcome},
    input::Frame,
    joint::control::Action,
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
/// a release would declare; without one the signature is the legacy
/// batch signature.
#[cfg(feature = "offline-tools")]
#[derive(Clone, Debug, Default)]
pub struct ObservationTap {
    pub schema: Option<mm_core::observation::Schema>,
    pub batches: Vec<TappedBatch>,
}
#[cfg(feature = "offline-tools")]
#[derive(Clone, Debug)]
pub struct TappedBatch {
    pub signature: String,
    /// None when the batch content could not be quantized.
    pub content: Option<mm_core::observation::Content>,
    pub apply_ns: u64,
}
/// Halt of a Binance MARGIN_CALL. Not cleared by reconciliation.
pub const MARGIN_CALL_HALT: &str = "margin_call";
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
    #[serde(default)]
    observation_schema: Option<mm_core::observation::Schema>,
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
        market.seed_sequence(
            engine
                .state()
                .source_sequences
                .get("public_book")
                .map_or(0, |x| x.0),
            engine.state().book.epoch,
        );
        Ok(Self {
            binding,
            last_private_transport_ns: 0,
            last_public_transport_ns: 0,
            market,
            fills: FillRegistry::default(),
            model: None,
            decision_shadow: false,
            shadow_proposal: RefCell::new(None),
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
        self.configure_model_inner(engine, release, true)
    }

    /// Install a deliberately synthetic release for connector state-machine
    /// tests. This entry point is absent from optimized production builds and
    /// is never reachable from service configuration or CLI input.
    #[cfg(debug_assertions)]
    pub fn configure_model_for_test(
        &mut self,
        engine: &mut Engine,
        release: ModelRelease,
    ) -> Result<()> {
        self.configure_model_inner(engine, release, false)
    }

    fn configure_model_inner(
        &mut self,
        engine: &mut Engine,
        release: ModelRelease,
        production_admission: bool,
    ) -> Result<()> {
        release.validate()?;
        // Reject an incomplete release before it can ever gate a production
        // decision. Startup fails closed; it does not silently install a
        // reduced model or claim that a Recorder is a Decision Shadow.
        if production_admission {
            Self::reject_incomplete_release(&release)?;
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

    /// Reject an incomplete release before installation. This is a structural
    /// admission floor, not evidence that the release is empirically calibrated.
    fn reject_incomplete_release(release: &ModelRelease) -> Result<()> {
        let artifact = &release.artifact;
        let model = &artifact.model;

        // A single hidden state (hidden_states == 1) is the test-fixture
        // shape: no posterior coordinates beyond the trivial mass, so it is
        // not a usable joint belief model for production decisions.
        if model.hidden_states == 1 {
            return Err("refusing incomplete release: hidden_states == 1 is a test fixture, not a production belief model".into());
        }

        if release.program.memory.is_empty() {
            return Err("refusing incomplete release: program.memory is empty; QR-Hawkes memory is required".into());
        }
        let (has_hawkes, has_queue_belief) = Self::release_has_joint_components(&release.program);
        if !has_hawkes {
            return Err(
                "refusing incomplete release: observation law has no QR-Hawkes mark term".into(),
            );
        }
        if !has_queue_belief {
            return Err(
                "refusing incomplete release: observation law has no queue-belief term".into(),
            );
        }
        if release
            .program
            .execution
            .as_ref()
            .and_then(|e| e.catalog.as_ref())
            .is_none()
        {
            return Err("refusing incomplete release: execution catalog is absent; order lifecycle belief is not represented".into());
        }
        if release.program.calibration_version.trim().is_empty()
            || model.calibration_version.trim().is_empty()
        {
            return Err("refusing incomplete release: empty calibration_version".into());
        }

        // Numerical error terms that the solver cannot compute must all be
        // declared (known) before a release admits decisions; unknown
        // interpolation / time-discretization / truncation errors mean the
        // decision gate has no bound and must not admit new risk.
        let unknown = artifact.unknown_value_errors();
        if !unknown.is_empty() {
            return Err(format!(
                "refusing incomplete release: unknown value error terms {unknown:?}; the decision gate has no error bound"
            ));
        }

        // A release that can increase risk needs a no-new-risk floor
        // (restricted_value) and a gated value (gated_value) whose admission
        // bound is finite; without them every risk-increasing action is
        // unsupported and the model must not be installed.
        if artifact.restricted_value.is_none() {
            return Err("refusing incomplete release: no restricted (no-new-risk) value; every action is treated as risk-increasing".into());
        }
        if artifact.gated_value.is_none() {
            return Err("refusing incomplete release: no gated value; risk-increasing actions cannot be admitted".into());
        }
        if let Some(gated) = &artifact.gated_value
            && (!gated.admission_bound.is_finite() || gated.admission_bound < 0.0)
        {
            return Err(
                "refusing incomplete release: gated value has no finite admission bound".into(),
            );
        }

        if release.calibration_evidence.is_none() {
            return Err(
                "refusing incomplete release: real-recording calibration evidence manifest is absent".into(),
            );
        }

        Ok(())
    }

    fn release_has_joint_components(program: &mm_core::joint::compile::Program) -> (bool, bool) {
        use mm_core::joint::belief_qvi::{Affine, Nonlinear};
        fn visit(value: &Affine, hawkes: &mut bool, queue: &mut bool) {
            for term in &value.nonlinear {
                match term {
                    Nonlinear::Queue { .. } => *queue = true,
                    Nonlinear::HawkesMark { .. } => *hawkes = true,
                    Nonlinear::Product { left, right }
                    | Nonlinear::Quotient {
                        numerator: left,
                        denominator: right,
                    } => {
                        visit(left, hawkes, queue);
                        visit(right, hawkes, queue);
                    }
                    Nonlinear::Hazard { features, .. } => {
                        for feature in features {
                            visit(feature, hawkes, queue);
                        }
                    }
                    Nonlinear::Exponential { field, .. } | Nonlinear::Logistic { field, .. } => {
                        visit(field, hawkes, queue)
                    }
                }
            }
        }
        fn visit_matrix(matrix: &[Vec<Affine>], hawkes: &mut bool, queue: &mut bool) {
            for value in matrix.iter().flatten() {
                visit(value, hawkes, queue);
            }
        }
        let mut hawkes = false;
        let mut queue = false;
        for mode in &program.modes {
            for flow in &mode.flows {
                for matrix in [&flow.hidden_rates, &flow.hidden_wealth] {
                    visit_matrix(matrix, &mut hawkes, &mut queue);
                }
                for vector in [&flow.drift, &flow.variance, &flow.wealth_rate] {
                    for value in vector {
                        visit(value, &mut hawkes, &mut queue);
                    }
                }
                for observation in &flow.observations {
                    visit_matrix(&observation.kernel, &mut hawkes, &mut queue);
                    visit_matrix(&observation.wealth, &mut hawkes, &mut queue);
                }
                if let Some(scheduled) = &flow.scheduled {
                    for observation in &scheduled.observations {
                        visit_matrix(&observation.kernel, &mut hawkes, &mut queue);
                        visit_matrix(&observation.wealth, &mut hawkes, &mut queue);
                    }
                }
            }
        }
        (hawkes, queue)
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
            return Ok(());
        }
        if self.fee_schedule_expired.is_some() {
            // No decision and no rewarm; resting quotes are withdrawn.
            return if self.decision_shadow {
                Ok(())
            } else {
                Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns)
            };
        }
        if config.recovery.is_none()
            && let Some(reason) = engine.state().model_unavailable.clone()
        {
            // No released recovery contract: an outage stays latched.
            engine.apply(Event::ModelFault { reason })?;
            return Ok(());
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
            // Without them the model cannot be confirmed usable: a resting
            // quote is withdrawn whatever the model's own state.
            return if self.decision_shadow {
                Ok(())
            } else {
                Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns)
            };
        }
        let result = (|| -> Result<()> {
            let received = observation_bridge::delivered(
                engine.state(),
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
                let initial = if config.recovery.is_some() {
                    artifact.rewarm(engine.state(), &config.initial, &received)?
                } else {
                    artifact.condition(engine.state(), &config.initial, &received)?
                };
                engine.apply(Event::ObservedPrior {
                    initial: Box::new(initial),
                    model_hash: mm_core::joint::controller::fingerprint(&artifact.model)?,
                    evidence_hash: config.prior_evidence_hash.clone(),
                    received: Box::new(received.clone()),
                    now_ns,
                })?;
            } else {
                let last = engine
                    .state()
                    .continuous_time
                    .ok_or("posterior time absent")?;
                if received.time <= last {
                    if signature.is_some() {
                        return Err(format!(
                            "multiple model batches share a physical timestamp: signature={signature:?}, received={}, previous={last}",
                            received.time
                        ));
                    }
                    return Ok(());
                }
                let base = match signature {
                    Some(s) => config
                        .batch_labels
                        .get(s)
                        .ok_or_else(|| {
                            format!("received batch outside released observation schema: {s}")
                        })?
                        .clone(),
                    None => None,
                };
                // The label names the execution change the batch caused, and
                // the flow is the one the last decision left active (the
                // baseline after an intervention, not the initial flow).
                let label = artifact.observation_label(engine.state(), base.as_deref())?;
                let flow_id = artifact.evidence_flow(engine.state(), &config.initial_flow);
                engine.apply(Event::ContinuousEvidence {
                    flow_id,
                    label,
                    received: received.clone(),
                    options: config.support.propagation(),
                    now_ns: Some(now_ns),
                    log_likelihood: None,
                })?;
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
            if Self::warm(engine, config, now_ns)
                && (self.decision_shadow
                    || matches!(
                        engine.next_work(now_ns, id),
                        Ok(Work::DecideContinuous { .. })
                    ))
            {
                if self.decision_shadow {
                    *self.shadow_proposal.borrow_mut() =
                        Some(engine.observe_continuous(received, now_ns)?);
                } else {
                    engine.decide_continuous(received, now_ns)?;
                }
            }
            Ok(())
        })();
        if let Err(reason) = result {
            match &config.recovery {
                None => {
                    engine.apply(Event::ModelFault { reason })?;
                }
                // Already unavailable: retried on later evidence, nothing to record.
                Some(_) if engine.state().continuous_state.is_none() => {}
                Some(policy) if engine.state().model_outages >= policy.maximum_rewarms => {
                    engine.apply(Event::ModelFault {
                        reason: format!("model outage bound exhausted: {reason}"),
                    })?;
                }
                Some(_) => {
                    engine.apply(Event::ModelUnavailable { reason, now_ns })?;
                }
            }
        }
        if !self.decision_shadow
            && let Some(policy) = &config.recovery
            && !Self::warm(engine, config, now_ns)
        {
            Self::cancel_resting(engine, policy.cancel_ttl_ns, now_ns)?;
        }
        Ok(())
    }
    /// Lifetime of a withdrawal cancel: the released one, else the health TTL
    /// (a legacy release has no recovery contract to state it).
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
    /// The posterior exists and has filtered for the released warm-up time.
    fn warm(engine: &Engine, config: &ModelIngress, now_ns: u64) -> bool {
        let Some(policy) = &config.recovery else {
            return true;
        };
        engine
            .state()
            .continuous_since_ns
            .and_then(|t| t.checked_add(policy.warmup_ns))
            .is_some_and(|t| now_ns >= t)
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
        if !matches!(
            engine.next_work(now_ns, id),
            Ok(Work::DecideContinuous { .. }
                | Work::WaitUntil { .. }
                | Work::RefreshPublicBook
                | Work::RefreshHealth
                | Work::RenewDeadman)
        ) {
            return Ok(());
        }
        // The outage is not a halt, so the latched emergency plan is empty
        // here; ask the kernel for the cancels directly. Orders with pending
        // commands are skipped (and excluded above) until reconciled.
        let commands = state
            .resting_cancels(id)
            .map_err(|reason| format!("failed to construct fail-closed cancel plan: {reason}"))?;
        if commands.is_empty() {
            return Ok(());
        }
        let expires_ns = now_ns
            .checked_add(cancel_ttl_ns)
            .ok_or("cancel deadline overflow")?;
        // Surface any refusal. The caller must distinguish no cancel work
        // from a failed protective transition; the service can then trip and
        // hand off to its independent recovery/watchdog path.
        engine
            .apply(Event::Prepare {
                plan: mm_core::joint::control::Plan { commands },
                now_ns,
                expires_ns,
            })
            .map_err(|reason| format!("failed to prepare fail-closed cancel plan: {reason}"))?;
        Ok(())
    }
    /// Released signature of a batch of `facts` arriving on `before`
    /// (`kinds` overrides the fact-type part, for a receipt the session
    /// derives itself). The legacy fact-type signature without a model or
    /// observation schema.
    fn signature(
        &self,
        before: &mm_core::engine::State,
        facts: &[mm_core::input::Fact],
        kinds: Option<&str>,
    ) -> Result<String> {
        let schema = self
            .model
            .as_ref()
            .and_then(|m| m.observation_schema.as_ref());
        #[cfg(feature = "offline-tools")]
        let schema = schema.or_else(|| self.tap.as_ref().and_then(|t| t.schema.as_ref()));
        match schema {
            None => {
                // Without a schema the signature is the fact-type signature,
                // optionally overridden by `kinds` (e.g. a receipt derives its
                // own label). No content needs to be computed.
                match kinds {
                    None => observation_bridge::batch_signature(before, facts, None),
                    Some(k) => Ok(k.to_owned()),
                }
            }
            Some(schema) => {
                let mut content = mm_core::observation::content(before, facts)?;
                if let Some(kinds) = kinds {
                    content.kinds = kinds.to_owned();
                }
                Ok(schema.signature(&content))
            }
        }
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
    fn apply_frame(
        &mut self,
        engine: &mut Engine,
        frame: Frame,
        apply_ns: u64,
        public_transport: bool,
    ) -> Result<u64> {
        let repeated = engine
            .state()
            .source_sequences
            .get(&frame.source)
            .is_some_and(|(seq, hash)| *seq == frame.sequence && *hash == frame.evidence_hash);
        // Content is read from the canonical state before the batch: the
        // book its trades hit and the queue its fills came from.
        // A batch whose content cannot be quantized still reaches the core;
        // its signature is then outside every released schema (refused).
        // Compute content once from pre-batch canonical state. Private source
        // names are part of the event kind because account/order user-stream
        // events can carry no canonical market or fill facts; they must not
        // collapse to the same empty signature.
        let schema = self
            .model
            .as_ref()
            .and_then(|m| m.observation_schema.as_ref());
        #[cfg(feature = "offline-tools")]
        let schema = schema.or_else(|| self.tap.as_ref().and_then(|t| t.schema.as_ref()));
        let (signature, _content) = observation_bridge::content(engine.state(), &frame.facts)
            .map(|mut content| {
                if frame.source.starts_with("private/") {
                    content.kinds = if content.kinds.is_empty() {
                        frame.source.clone()
                    } else {
                        format!("{}+{}", frame.source, content.kinds)
                    };
                }
                let signature = schema.map_or_else(
                    || content.kinds.clone(),
                    |schema| schema.signature(&content),
                );
                (signature, Some(content))
            })
            .unwrap_or_else(|e| (format!("unquantized:{e}"), None));
        let sequence = engine.apply(Event::EvidenceApplied {
            frame: Box::new(frame),
            applied_ns: apply_ns,
            public_transport,
        })?;
        if !repeated {
            #[cfg(feature = "offline-tools")]
            if let Some(tap) = &mut self.tap {
                tap.batches.push(TappedBatch {
                    signature: signature.clone(),
                    content: _content,
                    apply_ns,
                });
            }
            self.refresh_health(engine, apply_ns)?;
            self.observe_model(engine, Some(&signature), apply_ns)?;
            self.refresh_health(engine, apply_ns)?;
        }
        Ok(sequence)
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
        self.binding.bind_engine(engine)?;
        let mut next = self.market.clone();
        // Any frame on the public connection proves it alive at `receive_ns`;
        // health derived while committing this frame must already see that.
        let previous = std::mem::replace(&mut self.last_public_transport_ns, receive_ns);
        let committed = (|| {
            let Some(frame) = next.decode_canonical(raw, receive_ns, &engine.state().book)? else {
                self.refresh_health(engine, apply_ns)?;
                return Ok(None);
            };
            // Canonical facts, including BookInvalid, must reach the durable
            // core even when statistical observations are not supported. Do not
            // attach a placeholder ContinuousObservation without Delivered.
            // Commit adapter cursors only after the core accepts the frame.
            let kernel_health = self.kernel_health;
            self.apply_frame(engine, frame, apply_ns, kernel_health)
                .map(Some)
        })();
        match committed {
            // A frame without facts leaves the book unchanged but may still
            // advance adapter cursors (the Binance snapshot bridge).
            Ok(sequence) => {
                self.market = next;
                Ok(sequence)
            }
            Err(reason) => {
                self.last_public_transport_ns = previous;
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
        self.binding.check_state(engine.state())?;
        let result = self.private_inner(engine, raw, receive_ns, apply_ns, false);
        if result.is_err() {
            engine.apply(Event::Trip {
                reason: "private_evidence_invalid".into(),
            })?;
        }
        result
    }
    /// Apply a virtual private event from the explicitly local execution
    /// target. It uses the exact venue decoder and Core facts reducer, while
    /// keeping its source identity under `local_private/*` in the WAL.
    pub fn local_private_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
    ) -> Result<u64> {
        self.binding.check_state(engine.state())?;
        let result = self.private_inner(engine, raw, receive_ns, apply_ns, true);
        if result.is_err() {
            engine.apply(Event::Trip {
                reason: "private_evidence_invalid".into(),
            })?;
        }
        result
    }
    fn private_inner(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
        local: bool,
    ) -> Result<u64> {
        self.binding.bind_engine(engine)?;
        let evidence = private::decode(&self.binding, raw)?;
        let v = evidence.raw.get("data").unwrap_or(&evidence.raw);
        let source = v["e"].as_str().ok_or("missing private event")?;
        let source = format!(
            "{}{}",
            if local { "local_private/" } else { "private/" },
            source.trim_end_matches("_snapshot")
        );
        let mut next = self.clone();
        let (facts, external) = next.fills.facts(&self.binding, engine.state(), &evidence)?;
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
        if requires_account_refresh && !local {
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
        let sequence = engine
            .state()
            .source_sequences
            .get(&source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("private source sequence overflow")
            })?;
        let frame = Frame {
            run_id: self.binding.deployment.clone(),
            identity: self.binding.contract.identity.clone(),
            source,
            sequence,
            receive_ns,
            wall_time_ns: receive_ns,
            exchange_time_ns: None,
            evidence_hash: evidence.evidence_hash.clone(),
            facts,
            delivered: None,
            continuous: None,
        };
        let mut seq = next.canonical(engine, frame, apply_ns)?;
        if let Some((command_id, total, filled)) =
            correlated_cancelled_amendment(&self.binding, engine, &evidence)?
        {
            seq = engine.apply(Event::Receipt(Receipt {
                command_id,
                accepted: false,
                total,
                filled,
                terminal: true,
                evidence: evidence.evidence_hash.clone(),
            }))?;
        }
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
        self.market.disconnect();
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
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source: source.into(),
                sequence,
                receive_ns: now_ns,
                wall_time_ns: now_ns,
                exchange_time_ns: None,
                evidence_hash,
                facts: vec![],
                delivered: None,
                continuous: None,
            }),
            applied_ns: apply_ns,
            public_transport: false,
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
        let sequence = engine.apply(Event::EvidenceFrame(Box::new(Frame {
            run_id: self.binding.deployment.clone(),
            identity: self.binding.contract.identity.clone(),
            source: source.into(),
            sequence,
            receive_ns: now_ns,
            wall_time_ns: now_ns,
            exchange_time_ns: None,
            evidence_hash: evidence.evidence_hash.clone(),
            facts,
            delivered: None,
            continuous: None,
        })))?;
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
    /// A source reported missing public market events. The gap is not
    /// fabricated into a trade; an active posterior is invalidated and
    /// risk-increasing/resting intents are withdrawn under the release policy.
    pub fn public_source_gap(
        &mut self,
        engine: &mut Engine,
        reason: &str,
        now_ns: u64,
    ) -> Result<()> {
        self.binding.bind_engine(engine)?;
        let Some(config) = self.model.as_ref() else {
            return Ok(());
        };
        if engine.state().model_fault.is_some() || engine.state().continuous_state.is_none() {
            return Ok(());
        }
        engine.apply(Event::ModelUnavailable {
            reason: format!("public market source gap: {reason}"),
            now_ns,
        })?;
        if config.recovery.is_none() {
            engine.apply(Event::ModelFault {
                reason: format!("public market source gap without recovery contract: {reason}"),
            })?;
        }
        Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns)
    }
    /// See `expire_fee_schedule`.
    pub fn fee_schedule_expired(&self) -> Option<&str> {
        self.fee_schedule_expired.as_deref()
    }
    /// See `clear_clock_halt_on_reconcile`.
    pub fn set_clear_clock_halt_on_reconcile(&mut self, clear: bool) {
        self.clear_clock_halt_on_reconcile = clear;
    }
    #[cfg(test)]
    pub(crate) fn clears_clock_halt_on_reconcile(&self) -> bool {
        self.clear_clock_halt_on_reconcile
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
    pub fn recover(
        &self,
        engine: &mut Engine,
        coverage: crate::reconcile::Coverage,
        orders: &[crate::private::Order],
    ) -> Result<mm_core::recovery::Report> {
        let snapshot = crate::reconcile::snapshot(&self.binding, engine.state(), coverage, orders)?;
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
        }
        Ok(report)
    }

    /// Reconcile the explicit local account against the Core ledger and
    /// managed-order state. This path is available only to the local runtime;
    /// it is not exchange evidence and cannot authorize a live output route.
    pub(crate) fn reconcile_local_account(
        &mut self,
        engine: &mut Engine,
        seed: &crate::stream::Record,
        apply_ns: u64,
    ) -> Result<()> {
        self.binding.bind_engine(engine)?;
        if seed.kind != "local_account"
            || seed.venue != self.binding.venue
            || seed.environment != self.binding.environment
            || seed.symbol != self.binding.contract.identity.instrument
            || seed.receive_ns > apply_ns
        {
            return Err("invalid local account seed identity/time".into());
        }
        let receive_ns = seed.receive_ns;
        let state = engine.state();
        if state.book.invalid.is_some()
            || state.book.epoch == 0
            || state.book.sequence == 0
            || state.official_mark.is_none()
        {
            return Err("local account requires a valid canonical book and mark".into());
        }
        let source = "local_private/ACCOUNT_SNAPSHOT".to_owned();
        let sequence = state.source_sequences.get(&source).map_or(Ok(1), |s| {
            s.0.checked_add(1).ok_or("local account sequence overflow")
        })?;
        let evidence_hash = crate::hash(
            serde_json::to_vec(&(
                "local_account_snapshot",
                &self.binding.deployment,
                engine.state().sequence,
                &seed.payload,
            ))
            .map_err(|e| e.to_string())?
            .as_slice(),
        );
        engine.apply(Event::EvidenceApplied {
            frame: Box::new(Frame {
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source: source.clone(),
                sequence,
                receive_ns,
                wall_time_ns: receive_ns,
                exchange_time_ns: None,
                evidence_hash: evidence_hash.clone(),
                facts: vec![],
                delivered: None,
                continuous: None,
            }),
            applied_ns: apply_ns,
            public_transport: false,
        })?;
        let state = engine.state();
        let orders = state
            .orders
            .iter()
            .map(|(&id, managed)| mm_core::recovery::OrderFact {
                id,
                generation: managed.generation,
                side: managed.order.side,
                total: managed.order.total,
                filled: managed.order.filled,
                terminal: managed.order.terminal,
            })
            .collect();
        let residual_unit = 10i128
            .checked_pow(u32::from(
                mm_core::RESIDUAL_DECIMALS - self.binding.contract.money_decimals,
            ))
            .ok_or("local cash residual scale overflow")?;
        let residual = state
            .ledger
            .fee_residual()
            .checked_abs()
            .ok_or("local cash residual overflow")?;
        let equivalent_cash_tolerance = residual
            .checked_add(residual_unit - 1)
            .ok_or("local cash tolerance overflow")?
            / residual_unit;
        let snapshot = mm_core::recovery::Snapshot {
            identity: self.binding.contract.identity.clone(),
            started_ns: receive_ns,
            completed_ns: apply_ns,
            private_watermarks: [(source, sequence)].into_iter().collect(),
            complete_orders: true,
            complete_fills: true,
            complete_cash: true,
            position: state.ledger.position,
            equivalent_cash: state.ledger.cash_product_atoms,
            equivalent_cash_tolerance,
            money_decimals: self.binding.contract.money_decimals,
            orders,
            evidence_hash,
        };
        engine.apply(Event::Reconciliation(Box::new(snapshot)))?;
        let report = engine
            .state()
            .recovery
            .clone()
            .ok_or("local account recovery report missing")?;
        if !report.issues.is_empty() {
            return Err(format!("local account reconciliation failed: {:?}", report.issues).into());
        }
        for reason in self.reconcile_clears() {
            if engine.state().halted.contains(reason) {
                engine.apply(Event::ClearTrip {
                    reason: reason.into(),
                    reconciliation_hash: report.snapshot_hash.clone(),
                })?;
            }
        }
        self.last_private_transport_ns = receive_ns;
        let state = engine.state();
        let ttl = state
            .config
            .safety_policy
            .health_ttl_ms
            .checked_mul(1_000_000)
            .ok_or("local health TTL overflow")?;
        let valid_until_ns = apply_ns
            .checked_add(ttl)
            .ok_or("local health expiry overflow")?;
        let mark_price = state
            .official_mark
            .as_ref()
            .ok_or("local account mark disappeared")?
            .price_atoms;
        let equity = state
            .ledger
            .trading_wealth(mark_price, self.binding.contract.money_decimals)?;
        let notional = self.binding.contract.notional(
            mark_price,
            state
                .ledger
                .position
                .checked_abs()
                .ok_or("local position overflow")?,
        )?;
        let free_margin = equity
            .saturating_sub(self.binding.contract.required_margin(notional)?)
            .max(0);
        engine.apply(Event::Health(mm_core::engine::AccountHealth {
            observed_ns: apply_ns,
            valid_until_ns,
            mark_price,
            equity: equity.max(0),
            free_margin,
            position_equity: None,
            reconciled_position: state.ledger.position,
            facts_version: state
                .sequence
                .checked_add(1)
                .ok_or("local facts version overflow")?,
            public_valid_until_ns: valid_until_ns,
            private_valid_until_ns: valid_until_ns,
            strategy_valid_until_ns: valid_until_ns,
            transport_valid_until_ns: valid_until_ns,
            book_epoch: state.book.epoch,
            book_sequence: state.book.sequence,
        }))?;
        self.refresh_health(engine, apply_ns)
    }
    /// Confirm an order from a query begun after the durable attempt. The
    /// query-start time proves causal freshness; the separate receive time is
    /// when the returned evidence actually became available to Core.
    pub fn confirm_order(
        &self,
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
        let signature = self
            .signature(engine.state(), &[], Some("receipt"))
            .unwrap_or_else(|e| format!("unquantized:{e}"));
        self.binding.bind_engine(engine)?;
        engine.apply(Event::Receipt(
            receipt.ok_or("status does not prove command; UNKNOWN retained")?,
        ))?;
        // The query boundary was checked against current state in
        // `reconcile::receipt`; model time is the report's arrival, not when
        // the request began. The prior Core clock may precede this response.
        self.observe_model(engine, Some(&signature), receive_ns)?;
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
        let evidence_hash = crate::hash(&response.body);
        engine.apply(Event::TransportEvidence {
            command_id,
            evidence_hash: evidence_hash.clone(),
        })?;
        let signature = self
            .signature(engine.state(), &[], Some("receipt"))
            .unwrap_or_else(|error| format!("unquantized:{error}"));
        let uncertainty =
            crate::execution::settle(engine, &self.binding, command_id, response, &evidence_hash);
        if uncertainty.is_some()
            && engine.state().commands[&command_id].status
                == mm_core::engine::CommandStatus::Attempted
        {
            engine.apply(Event::Timeout { command_id })?;
        }
        if uncertainty.is_none() {
            self.observe_model(engine, Some(&signature), engine.state().clock_ns)?;
        }
        Ok(uncertainty)
    }
    /// Executes at most one already-authorized core task. Caller refreshes
    /// account/model evidence for returned Reconcile/Refresh/Decide work.
    pub fn step(
        &self,
        engine: &mut Engine,
        adapters: &crate::registry::AdapterRegistry,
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
                let mut receipt_signature = None;
                let outcome = crate::execution::dispatch_with_observer(
                    engine,
                    &self.binding,
                    command_id,
                    adapters,
                    client,
                    credentials,
                    options,
                    clock,
                    |before_receipt| {
                        receipt_signature = Some(
                            self.signature(before_receipt.state(), &[], Some("receipt"))
                                .unwrap_or_else(|error| format!("unquantized:{error}")),
                        );
                    },
                )?;
                self.observe_model(engine, receipt_signature.as_deref(), clock.now_ns()?)?;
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

    /// Execute one Core command through the explicitly local output route.
    /// Local feedback is submitted to the daemon's bounded ingress queue and
    /// later applied by this same Session/Core reducer.
    pub fn step_local(
        &self,
        engine: &mut Engine,
        adapters: &crate::registry::AdapterRegistry,
        options: DispatchOptions<'_>,
        clock: &mut impl MonotonicClock,
        maximum_feedback_records: usize,
        enqueue_feedback: impl FnMut(crate::stream::Record) -> Result<()>,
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
                let outcome = crate::execution::dispatch_local(
                    engine,
                    &self.binding,
                    command_id,
                    adapters,
                    options,
                    clock,
                    maximum_feedback_records,
                    |_| {},
                    enqueue_feedback,
                )?;
                Ok(Step::Sent(outcome.outcome))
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
    engine: &Engine,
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
    if evidence.orders[0].exchange_order_id != order_id.to_string() {
        return Ok(None);
    }
    let Some(order) = engine.state().orders.get(&order_id) else {
        return Ok(None);
    };
    let observed = &evidence.orders[0];
    if !observed.terminal
        || observed.symbol != binding.contract.identity.instrument
        || observed.side != order.order.side
        || observed.total != order.order.total
        || observed.filled != order.order.filled
        || observed.price != Some(order.price)
    {
        return Ok(None);
    }
    let lot = binding.contract.units().lot;
    let tick = binding.contract.units().tick;
    let mut match_command = None;
    for (&command_id, intent) in &engine.state().commands {
        if !matches!(
            intent.status,
            CommandStatus::Attempted | CommandStatus::Unknown
        ) || intent.request_serial.is_none()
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
        if key.id != order_id {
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
            || intent.previous_price != Some(order.price)
            || (requested_total == order.order.total && requested_price == order.price)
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
        let config: ConfigFile =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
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
        let config: ConfigFile =
            serde_json::from_str(include_str!("../../../examples/binance-service.json")).unwrap();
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

#[cfg(all(test, feature = "live-orders"))]
mod binance_private_event_tests {
    //! Every documented Binance user-data event, from the official examples
    //! (tests/fixtures/binance/README.md), through `Session::private`.
    //! Offline; documentation samples, not live traffic.
    use super::*;
    use crate::Venue;
    use crate::execution::outcome_tests::{POST, attempted_bound, post};
    use serde_json::{Value, json};

    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!("../tests/fixtures/binance/", $name, ".json"))
        };
    }

    fn session() -> (tempfile::TempDir, Engine, Session) {
        let (dir, engine, b) = attempted_bound(Venue::Binance, post);
        let session = Session::new(b, &engine).unwrap();
        (dir, engine, session)
    }

    fn halts(engine: &Engine) -> Vec<String> {
        engine.state().halted.iter().cloned().collect()
    }

    /// Applies one frame; returns the halts it added.
    fn apply(engine: &mut Engine, session: &mut Session, v: &Value) -> Result<Vec<String>> {
        let before = halts(engine);
        let receive_ns = engine.state().clock_ns.max(1) + 1;
        session.private(engine, &serde_json::to_vec(v).unwrap(), receive_ns)?;
        Ok(halts(engine)
            .into_iter()
            .filter(|h| !before.contains(h))
            .collect())
    }

    /// ALGO_UPDATE is pushed "When new algo order created, order status
    /// changed"; a NEW algo order is held by the Algo Service until it
    /// triggers, so the open-order reads recovery compares never list it.
    /// This system places no algo, strategy or grid order, so any of these
    /// events (or a conditional trigger reject) means orders it does not
    /// control in its dedicated account, which reconciliation cannot see:
    /// no new risk until an operator clears the halt. Before the review fix
    /// they were recorded and latched nothing.
    #[test]
    fn algo_strategy_and_grid_events_halt_until_an_operator_clears_them() {
        for raw in [
            fixture!("CONDITIONAL_ORDER_TRIGGER_REJECT"),
            fixture!("STRATEGY_UPDATE"),
            fixture!("GRID_UPDATE"),
            fixture!("ALGO_UPDATE"),
        ] {
            let (_dir, mut engine, mut session) = session();
            let v: Value = serde_json::from_str(raw).unwrap();
            let source = format!("private/{}", v["e"].as_str().unwrap());
            let added = apply(&mut engine, &mut session, &v).unwrap();
            assert_eq!(added, vec![EXTERNAL_ALGO_HALT.to_string()], "{raw}");
            // Recorded: the kernel holds the frame's source sequence.
            assert_eq!(engine.state().source_sequences[&source].0, 1);
            // Not evidence trouble, and not cleared by a reconciliation.
            assert!(!engine.state().halted.contains("private_evidence_invalid"));
            assert!(!session.reconcile_clears().contains(&EXTERNAL_ALGO_HALT));
        }
    }

    #[test]
    fn margin_call_halts_new_risk_until_an_operator_clears_it() {
        let (_dir, mut engine, mut session) = session();
        let v: Value = serde_json::from_str(fixture!("MARGIN_CALL")).unwrap();
        let added = apply(&mut engine, &mut session, &v).unwrap();
        assert!(added.contains(&MARGIN_CALL_HALT.to_string()), "{added:?}");
        assert!(!added.contains(&"private_evidence_invalid".to_string()));
        assert!(engine.state().safety.emergency_reason.is_some());
        // A clean reconciliation does not clear it by itself.
        assert!(!session.reconcile_clears().contains(&MARGIN_CALL_HALT));
    }

    #[test]
    fn account_config_update_leaves_the_account_modes_unproven() {
        for raw in [
            fixture!("ACCOUNT_CONFIG_UPDATE_leverage"),
            fixture!("ACCOUNT_CONFIG_UPDATE_multi_assets"),
        ] {
            let (_dir, mut engine, mut session) = session();
            let v: Value = serde_json::from_str(raw).unwrap();
            let added = apply(&mut engine, &mut session, &v).unwrap();
            assert!(added.contains(&ACCOUNT_MODE_HALT.to_string()), "{added:?}");
            assert!(!added.contains(&"private_evidence_invalid".to_string()));
            assert_eq!(engine.state().source_sequences[ACCOUNT_CONFIG_SOURCE].0, 1);
            // Recovery proves the modes again (and refuses to commit on a
            // proof older than the update), so reconciliation may clear it.
            assert!(session.reconcile_clears().contains(&ACCOUNT_MODE_HALT));
        }
    }

    #[test]
    fn account_update_and_listen_key_expiry_are_known_events() {
        let (_dir, mut engine, mut session) = session();
        let mut v: Value = serde_json::from_str(fixture!("ACCOUNT_UPDATE")).unwrap();
        v["a"]["B"][0]["a"] = json!("USDC");
        let added = apply(&mut engine, &mut session, &v).unwrap();
        assert_eq!(added, vec!["account_refresh_required".to_string()]);
        let v: Value = serde_json::from_str(fixture!("listenKeyExpired")).unwrap();
        let added = apply(&mut engine, &mut session, &v).unwrap();
        assert_eq!(added, vec!["private_connection_lost".to_string()]);
    }

    #[test]
    fn an_undocumented_event_is_still_invalid_evidence() {
        let (_dir, mut engine, mut session) = session();
        let v = json!({"e": "UNDOCUMENTED_EVENT", "E": 1, "T": 1});
        assert!(apply(&mut engine, &mut session, &v).is_err());
        assert!(engine.state().halted.contains("private_evidence_invalid"));
    }

    /// The documented TRADE_LITE as an execution of our resting buy.
    fn trade_lite(session: &Session) -> Value {
        let mut v: Value = serde_json::from_str(fixture!("TRADE_LITE")).unwrap();
        v["s"] = json!("BTCUSDC");
        v["c"] = json!(session.binding.client_id(POST).unwrap());
        v["l"] = json!("0.001");
        v["L"] = json!("49.5");
        v
    }
    /// The documented ORDER_TRADE_UPDATE as the full event of that execution.
    fn order_trade_update(session: &Session, lite: &Value) -> Value {
        let mut v: Value = serde_json::from_str(fixture!("ORDER_TRADE_UPDATE")).unwrap();
        let o = &mut v["o"];
        o["s"] = json!("BTCUSDC");
        o["c"] = lite["c"].clone();
        o["S"] = json!("BUY");
        o["o"] = json!("LIMIT");
        o["ps"] = json!("BOTH");
        o["p"] = json!("49.5");
        o["x"] = json!("TRADE");
        o["X"] = json!("FILLED");
        o["i"] = lite["i"].clone();
        o["l"] = json!("0.001");
        o["z"] = json!("0.001");
        o["L"] = json!("49.5");
        o["t"] = lite["t"].clone();
        o["N"] = json!("USDC");
        o["n"] = json!("0.0010");
        let _ = session;
        v
    }

    #[test]
    fn trade_lite_and_the_full_update_book_one_execution_once() {
        for lite_first in [true, false] {
            let (_dir, mut engine, mut session) = session();
            let cash = engine.state().ledger.cash_product_atoms;
            let lite = trade_lite(&session);
            let full = order_trade_update(&session, &lite);
            let frames = if lite_first {
                [lite.clone(), full.clone()]
            } else {
                [full.clone(), lite.clone()]
            };
            for (i, v) in frames.iter().enumerate() {
                let added = apply(&mut engine, &mut session, v).unwrap();
                assert!(!added.contains(&"private_evidence_invalid".to_string()));
                if lite_first && i == 0 {
                    // Booked at once, fee still unknown.
                    assert_eq!(engine.state().ledger.position, 1);
                    assert_eq!(engine.state().ledger.missing_fees(), 1);
                }
            }
            let ledger = &engine.state().ledger;
            assert_eq!(ledger.position, 1, "lite first: {lite_first}");
            assert_eq!(ledger.missing_fees(), 0);
            // 0.001 x 49.5 = 0.0495 USDC plus the 0.0010 fee, once.
            assert_eq!(ledger.cash_product_atoms, cash - 495 - 10);
        }
    }

    #[test]
    fn closeout_and_manual_executions_on_the_stream_are_unreconciled_not_invalid() {
        // The documented special client ids, and the example's own "TEST".
        for client in [
            "autoclose-XXX",
            "adl_autoclose",
            "settlement_autoclose-XXX",
            "TEST",
        ] {
            let (_dir, mut engine, mut session) = session();
            let lite = trade_lite(&session);
            let mut v = order_trade_update(&session, &lite);
            v["o"]["c"] = json!(client);
            v["o"]["S"] = json!("SELL");
            v["o"]["o"] = json!("LIQUIDATION");
            let added = apply(&mut engine, &mut session, &v).unwrap();
            assert_eq!(
                added,
                vec!["account_refresh_required".to_string()],
                "{client}"
            );
            assert_eq!(engine.state().ledger.position, 0, "{client}: not booked");
            let mut lite = lite;
            lite["c"] = json!(client);
            apply(&mut engine, &mut session, &lite).unwrap();
            assert!(!engine.state().halted.contains("private_evidence_invalid"));
        }
    }

    #[test]
    fn trade_lite_of_an_order_this_system_did_not_place_is_unreconciled() {
        let (_dir, mut engine, mut session) = session();
        // As documented: client id z8hc..., an order this system never sent.
        let mut v: Value = serde_json::from_str(fixture!("TRADE_LITE")).unwrap();
        v["s"] = json!("BTCUSDC");
        let added = apply(&mut engine, &mut session, &v).unwrap();
        assert_eq!(added, vec!["account_refresh_required".to_string()]);
        assert_eq!(engine.state().ledger.position, 0);
    }
}
