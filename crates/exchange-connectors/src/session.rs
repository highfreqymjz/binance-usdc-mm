//! Atomic adapter-to-core ingest and one-step scheduler integration. Model work
//! is returned to the shared controller; the adapter never invents proposals.
use crate::{
    Result, Venue,
    auth::Credentials,
    execution::{Binding, DispatchOptions},
    market::MarketAdapter,
    observation_bridge::{self, ModelRecovery, ModelRelease, SupportDomain},
    private::{self, FillRegistry},
    rest::Client,
};
use mm_core::{
    engine::{Engine, Event, Work},
    handoff::{MonotonicClock, Outcome},
    input::Frame,
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
#[derive(Clone, Serialize, Deserialize)]
pub struct Session {
    pub binding: Binding,
    #[serde(default)]
    last_private_transport_ns: u64,
    #[serde(default)]
    last_public_transport_ns: u64,
    #[serde(default)]
    private_snapshots: std::collections::BTreeSet<String>,
    market: MarketAdapter,
    fills: FillRegistry,
    private_sequences: BTreeMap<String, u64>,
    #[serde(default)]
    model: Option<ModelIngress>,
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
    #[serde(skip)]
    tap: Option<ObservationTap>,
    /// Public, read-only decision shadow (`ConfigFile::decision_shadow`):
    /// the released policy's proposal at each review, computed on a copy of
    /// the released artifact and only reported (`take_shadow_proposals`).
    /// Nothing is prepared in the kernel and nothing can be sent.
    #[serde(skip)]
    shadow: Option<std::sync::Arc<std::sync::Mutex<DecisionShadow>>>,
}
struct DecisionShadow {
    artifact: mm_core::joint::qvi_runtime::Artifact,
    /// Review time (posterior seconds) of the last proposal.
    next_review: Option<f64>,
    proposals: Vec<ShadowProposal>,
}
/// One decision of the shadow: the proposal the released policy makes at
/// this batch (or why it could not), and how long computing it took.
#[derive(Clone, Debug)]
pub struct ShadowProposal {
    /// Service clock at which the batch it was decided on was applied.
    pub now_ns: u64,
    /// Local receive time of the latest public frame when it was decided
    /// (receive to proposal = `now_ns - receive_ns + compute_ns`).
    pub receive_ns: u64,
    /// Wall time of `propose` itself.
    pub compute_ns: u64,
    pub proposal: std::result::Result<mm_core::joint::qvi_runtime::Proposal, String>,
}
/// Signature and content of each batch the session committed, in order, as
/// the model would have been handed them (audit A2). The schema is the one
/// a release would declare; without one the signature is the legacy
/// fact-type signature.
#[derive(Clone, Debug, Default)]
pub struct ObservationTap {
    pub schema: Option<mm_core::observation::Schema>,
    pub batches: Vec<TappedBatch>,
}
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
    /// The support argument is retained for caller compatibility. Model ingestion
    /// requires a versioned observation schema and complete Delivered payload;
    /// this session currently commits canonical facts only (#55/#57).
    pub fn new(binding: Binding, engine: &Engine, _support: SupportDomain) -> Result<Self> {
        binding.check_state(engine.state())?;
        let identity = binding.contract.identity.clone();
        let mut market = MarketAdapter::new(
            binding.venue,
            identity.clone(),
            binding.contract.units().clone(),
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
            private_snapshots: std::collections::BTreeSet::new(),
            market,
            fills: FillRegistry::default(),
            private_sequences: BTreeMap::new(),
            model: None,
            kernel_health: true,
            clear_shutdown_on_reconcile: false,
            clear_clock_halt_on_reconcile: false,
            fee_schedule_expired: None,
            tap: None,
            shadow: None,
        })
    }
    /// Load only a precomputed release. No compile/fit/solve call is reachable here.
    pub fn configure_model(&mut self, engine: &mut Engine, release: ModelRelease) -> Result<()> {
        release.validate()?;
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
        if let Some(active) = &engine.state().continuous {
            if mm_core::joint::controller::fingerprint(active)? != release.artifact_hash {
                return Err("resume release differs from WAL model".into());
            }
        } else {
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
    /// Kraken: the first (snapshot) frame of each subscribed private feed has
    /// been committed in this connection. Binance: the private transport is up.
    pub fn private_ready(&self) -> bool {
        if self.binding.venue == Venue::Kraken {
            ["fills", "open_orders", "open_positions", "balances"]
                .iter()
                .all(|s| self.private_snapshots.contains(&format!("private/{s}")))
        } else {
            self.last_private_transport_ns != 0
        }
    }
    /// Derive health only from committed facts and proven transport state.
    /// This method never manufactures account reconciliation or posterior state.
    pub fn refresh_health(&self, engine: &mut Engine, now_ns: u64) -> Result<()> {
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
    /// Turns on the decision shadow for the release `configure_model`
    /// installed. Public and read-only: proposals are computed on a copy of
    /// the artifact, never applied to the kernel and never sent.
    pub fn enable_decision_shadow(&mut self, engine: &Engine) -> Result<()> {
        let artifact = engine
            .state()
            .continuous
            .as_deref()
            .cloned()
            .ok_or("decision shadow needs an installed model release")?;
        self.shadow = Some(std::sync::Arc::new(std::sync::Mutex::new(DecisionShadow {
            artifact,
            next_review: None,
            proposals: Vec::new(),
        })));
        Ok(())
    }
    /// The state the shadow decides on: the committed one, with (when no
    /// account was read, as in a public shadow) an assumed flat account
    /// holding `core.initial_cash`, valued at the official mark and valid
    /// at `now_ns` only. Used for nothing but the shadow's proposal.
    fn assumed_flat_account(
        state: &mm_core::engine::State,
        now_ns: u64,
    ) -> Result<mm_core::engine::State> {
        let mut assumed = state.clone();
        if assumed.health.is_none() {
            let mark = assumed
                .official_mark
                .as_ref()
                .ok_or("official mark evidence missing")?
                .price_atoms;
            let cash = assumed.config.initial_cash;
            let until = now_ns.checked_add(1).ok_or("clock overflow")?;
            assumed.health = Some(mm_core::engine::AccountHealth {
                observed_ns: now_ns,
                valid_until_ns: until,
                mark_price: mark,
                equity: cash,
                free_margin: cash,
                position_equity: None,
                reconciled_position: 0,
                facts_version: 0,
                public_valid_until_ns: until,
                private_valid_until_ns: until,
                strategy_valid_until_ns: until,
                transport_valid_until_ns: until,
                book_epoch: assumed.book.epoch,
                book_sequence: assumed.book.sequence,
            });
        }
        Ok(assumed)
    }
    /// The shadow's proposals since the last call, in order.
    pub fn take_shadow_proposals(&mut self) -> Vec<ShadowProposal> {
        self.shadow
            .as_ref()
            .map(|s| std::mem::take(&mut s.lock().unwrap_or_else(|e| e.into_inner()).proposals))
            .unwrap_or_default()
    }
    pub fn tick_model(&mut self, engine: &mut Engine, now_ns: u64) -> Result<()> {
        self.refresh_health(engine, now_ns)?;
        if self.tick_due(engine, now_ns) {
            self.observe_model(engine, None, now_ns)?;
        }
        self.refresh_health(engine, now_ns)
    }
    /// Whether a loop turn without market evidence propagates the posterior
    /// to now (a no-arrival `ContinuousEvidence`): when a decision is due
    /// (the kernel's last decision, or the shadow's, has reached its review;
    /// no decision yet), when the posterior is not live, or when the release's
    /// review bound has passed since the last update. Otherwise the next
    /// market batch or due review propagates it over the whole interval at
    /// once. Each such record was one per loop turn: with a fast loop about
    /// 1 200 a second on the Tokyo server (1.25 GB an hour of core WAL), none
    /// of them used by a decision.
    fn tick_due(&self, engine: &Engine, now_ns: u64) -> bool {
        let state = engine.state();
        let (Some(artifact), Some(last), Some(_)) = (
            state.continuous.as_ref(),
            state.continuous_time,
            state.continuous_state.as_ref(),
        ) else {
            return true;
        };
        let now = now_ns as f64 / 1e9;
        if now - last >= artifact.maximum_review_seconds {
            return true;
        }
        match &self.shadow {
            Some(shadow) => shadow
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .next_review
                .is_none_or(|review| now >= review),
            None => state
                .last_continuous
                .as_ref()
                .is_none_or(|p| now >= p.decision.next_review),
        }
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
            return Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns);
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
            return Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns);
        }
        let result = (|| -> Result<()> {
            // Admit the committed canonical state against the released support
            // domain before any observation label is emitted.
            config.support.check(engine.state())?;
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
                    model_hash: artifact.model_hash()?,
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
                        return Err("multiple model batches share a physical timestamp".into());
                    }
                    return Ok(());
                }
                let base = match signature {
                    Some(s) => config
                        .batch_labels
                        .get(s)
                        .ok_or("received batch outside released observation schema")?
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
            // The shadow decides at its own reviews (the released
            // `next_review`), as the scheduler would from flat with no
            // orders; a failure is reported, never a model fault.
            let mut shadow = self
                .shadow
                .as_ref()
                .filter(|_| Self::warm(engine, config, now_ns))
                .map(|s| s.lock().unwrap_or_else(|e| e.into_inner()));
            if let Some(shadow) = shadow.as_deref_mut()
                && shadow.next_review.is_none_or(|t| received.time >= t)
            {
                let started = std::time::Instant::now();
                let proposal = Self::assumed_flat_account(engine.state(), now_ns)
                    .and_then(|assumed| shadow.artifact.propose(&assumed, &received, now_ns))
                    .map_err(|e| e.to_string());
                if let Ok(p) = &proposal {
                    shadow.next_review = Some(p.decision.next_review);
                }
                shadow.proposals.push(ShadowProposal {
                    now_ns,
                    receive_ns: self.last_public_transport_ns,
                    compute_ns: u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                    proposal,
                });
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
            if matches!(
                engine.next_work(now_ns, id),
                Ok(Work::DecideContinuous { .. })
            ) && Self::warm(engine, config, now_ns)
            {
                engine.decide_continuous(received, now_ns)?;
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
        if let Some(policy) = &config.recovery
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
        let Ok(commands) = state.resting_cancels(id) else {
            return Ok(());
        };
        if commands.is_empty() {
            return Ok(());
        }
        let expires_ns = now_ns
            .checked_add(cancel_ttl_ns)
            .ok_or("cancel deadline overflow")?;
        // A refused cancel leaves core state unchanged and is retried next turn.
        let _ = engine.apply(Event::Prepare {
            plan: mm_core::joint::control::Plan { commands },
            now_ns,
            expires_ns,
        });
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
        let schema = match &self.model {
            Some(m) => m.observation_schema.as_ref(),
            None => self.tap.as_ref().and_then(|t| t.schema.as_ref()),
        };
        match schema {
            None => {
                Ok(kinds.map_or_else(|| observation_bridge::batch_signature(facts), str::to_owned))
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
    pub fn set_observation_tap(&mut self, tap: Option<ObservationTap>) -> Option<ObservationTap> {
        std::mem::replace(&mut self.tap, tap)
    }
    /// Takes the batches recorded since the last call.
    pub fn take_tapped(&mut self) -> Vec<TappedBatch> {
        self.tap
            .as_mut()
            .map(|t| std::mem::take(&mut t.batches))
            .unwrap_or_default()
    }
    /// All registered adapters, including synthetic sources, use this boundary.
    pub fn canonical(&mut self, engine: &mut Engine, frame: Frame, apply_ns: u64) -> Result<u64> {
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
        let signature = self
            .signature(engine.state(), &frame.facts, None)
            .unwrap_or_else(|e| format!("unquantized:{e}"));
        let content = self
            .tap
            .is_some()
            .then(|| mm_core::observation::content(engine.state(), &frame.facts).ok())
            .flatten();
        let sequence = engine.apply(Event::EvidenceApplied {
            frame: Box::new(frame),
            applied_ns: apply_ns,
            public_transport,
        })?;
        if !repeated {
            if let Some(tap) = &mut self.tap {
                tap.batches.push(TappedBatch {
                    signature: signature.clone(),
                    content,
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
        let result = self.private_inner(engine, raw, receive_ns, apply_ns);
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
    ) -> Result<u64> {
        self.binding.bind_engine(engine)?;
        let evidence = private::decode(&self.binding, raw)?;
        let v = evidence.raw.get("data").unwrap_or(&evidence.raw);
        let source = if self.binding.venue == Venue::Kraken {
            v["feed"].as_str().ok_or("missing private feed")?
        } else {
            v["e"].as_str().ok_or("missing private event")?
        };
        let source = format!("private/{}", source.trim_end_matches("_snapshot"));
        let mut next = self.clone();
        if v["feed"]
            .as_str()
            .is_some_and(|s| s.ends_with("_snapshot") || s == "open_positions")
        {
            // Kraken documents `fills_snapshot`, `open_orders_snapshot` and
            // `balances_snapshot`, but the snapshot of `open_positions` keeps
            // the feed name itself (the page documents only that full-list
            // message). Its first frame is therefore the snapshot.
            next.private_snapshots.insert(source.clone());
        }

        // Kraken documents `seq` only as "The subscription message sequence
        // number" (its snapshot example has 36 then 39), with no promise that
        // consecutive fills are consecutive numbers. So the only check here is
        // that every delta fill is above the highest `seq` already seen; a
        // jump is accepted. This cannot detect a lost delta: that is caught by
        // the periodic reconciliation, which reads the fill history and the
        // account position over REST and refuses to clear on any difference.
        // The snapshot anchors the sequence even when it is empty (a new
        // account), at 0: documented `seq` values are positive.
        if self.binding.venue == Venue::Kraken && v["feed"] == "fills_snapshot" {
            let mut max = 0;
            for fill in v["fills"].as_array().ok_or("missing fills snapshot")? {
                let seq = fill["seq"]
                    .as_u64()
                    .ok_or("missing private fill sequence")?;
                max = max.max(seq);
            }
            next.private_sequences.insert(source.clone(), max);
        } else if self.binding.venue == Venue::Kraken && v["feed"] == "fills" {
            let Some(&old) = next.private_sequences.get(&source) else {
                engine.apply(Event::Trip {
                    reason: "private_sequence_unanchored".into(),
                })?;
                return Err("private sequence anchor requires overlapping recovery".into());
            };
            let mut highest = old;
            for fill in v["fills"].as_array().ok_or("missing fills")? {
                let seq = fill["seq"]
                    .as_u64()
                    .ok_or("missing private fill sequence")?;
                // Fills of one message may share its sequence number; each
                // must still be above everything seen before this message.
                if seq <= old {
                    engine.apply(Event::Trip {
                        reason: "private_stream_gap".into(),
                    })?;
                    return Err("private sequence not increasing; overlapping recovery".into());
                }
                highest = highest.max(seq);
            }
            next.private_sequences.insert(source.clone(), highest);
        }
        let (facts, external) = next.fills.facts(&self.binding, engine.state(), &evidence)?;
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
            evidence_hash: evidence.evidence_hash,
            facts,
            delivered: None,
            continuous: None,
        };
        let mut seq = next.canonical(engine, frame, apply_ns)?;
        // A fill of an order this system did not place (`FillRegistry::facts`)
        // leaves the position unconfirmed: reconcile before any new risk.
        if external > 0
            || !evidence.orders.is_empty()
            || !evidence.removed.is_empty()
            || matches!(v["feed"].as_str(), Some("open_positions" | "balances"))
            || matches!(
                v["e"].as_str(),
                Some("ACCOUNT_UPDATE" | "MARGIN_CALL" | "ACCOUNT_CONFIG_UPDATE")
            )
        {
            seq = engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?;
        }
        if self.binding.venue == Venue::Binance {
            let halt = match v["e"].as_str() {
                // "When the user's position risk ratio is too high": no new
                // risk, and an alert, until an operator clears it after a
                // complete reconciliation. Not cleared automatically.
                Some("MARGIN_CALL") => Some(MARGIN_CALL_HALT),
                // A leverage or multi-assets change: the modes recovery
                // proved (one-way, single-asset, isolated) are no longer
                // proven until a recovery reads them again after it.
                Some("ACCOUNT_CONFIG_UPDATE") => Some(ACCOUNT_MODE_HALT),
                // Normally ends the connection before it reaches here.
                Some("listenKeyExpired") => Some("private_connection_lost"),
                // Algo (conditional), strategy and grid orders: this system
                // places none. A NEW algo order waits in the Algo Service,
                // outside the open-order reads recovery compares, so a
                // reconciliation cannot prove it gone: no new risk until an
                // operator clears this after checking the account. Its
                // executions, if any, also arrive as ORDER_TRADE_UPDATE.
                Some(
                    "ALGO_UPDATE"
                    | "STRATEGY_UPDATE"
                    | "GRID_UPDATE"
                    | "CONDITIONAL_ORDER_TRIGGER_REJECT",
                ) => Some(EXTERNAL_ALGO_HALT),
                _ => None,
            };
            if let Some(reason) = halt {
                seq = engine.apply(Event::Trip {
                    reason: reason.into(),
                })?;
            }
        }
        next.last_private_transport_ns = receive_ns;
        *self = next;
        Ok(seq)
    }
    pub fn disconnect(&mut self, engine: &mut Engine, private: bool) -> Result<()> {
        if private {
            self.last_private_transport_ns = 0;
            self.private_sequences.clear();
            self.private_snapshots.clear();
            engine.apply(Event::Trip {
                reason: "private_connection_lost".into(),
            })?;
        } else {
            self.disconnect_public(engine, "public_connection_lost")?;
        }
        Ok(())
    }
    /// One frame of the read-only reference stream (a Binance `bookTicker`
    /// of the reference instrument, combined-stream form): its best bid and
    /// ask, in this contract's price atoms, enter the core at the local
    /// receive time as an `ExternalQuote`. It is not a model batch (no
    /// observation label, no decision): it feeds the next market batch's
    /// `xdev` token only. Anything else on the stream is ignored.
    pub fn reference_at(
        &mut self,
        engine: &mut Engine,
        symbol: &str,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
    ) -> Result<Option<u64>> {
        let v: serde_json::Value =
            serde_json::from_slice(raw).map_err(|_| "invalid reference frame")?;
        let data = v.get("data").unwrap_or(&v);
        if data["e"] != "bookTicker" {
            return Ok(None);
        }
        if !data["s"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(symbol))
        {
            return Err("reference frame of another symbol".into());
        }
        let decimals = engine.state().config.contract.units().price_decimals;
        let price = |key: &str| -> Result<i64> {
            Self::decimal_atoms(
                data[key].as_str().ok_or("reference price missing")?,
                decimals,
            )
        };
        let quote = mm_core::facts::ExternalQuote {
            symbol: symbol.to_ascii_uppercase(),
            bid: price("b")?,
            ask: price("a")?,
            receive_ns,
        };
        self.reference_frame(
            engine,
            vec![mm_core::input::Fact::ExternalQuote(quote)],
            raw,
            receive_ns,
            apply_ns,
        )
        .map(Some)
    }
    /// The reference stream ended or failed: its quote is unknown (`xdev=na`)
    /// until the next one. The traded instrument's book is not touched.
    pub fn reference_lost(&mut self, engine: &mut Engine, reason: &str, now_ns: u64) -> Result<()> {
        if engine.state().external_quote.is_none() {
            return Ok(());
        }
        self.reference_frame(
            engine,
            vec![mm_core::input::Fact::ExternalQuoteLost(reason.into())],
            reason.as_bytes(),
            now_ns.max(engine.state().clock_ns),
            now_ns,
        )
        .map(|_| ())
    }
    fn reference_frame(
        &mut self,
        engine: &mut Engine,
        facts: Vec<mm_core::input::Fact>,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
    ) -> Result<u64> {
        const SOURCE: &str = "public_reference";
        let sequence = engine
            .state()
            .source_sequences
            .get(SOURCE)
            .map_or(0, |x| x.0)
            .checked_add(1)
            .ok_or("reference sequence overflow")?;
        let identity = self.binding.contract.identity.clone();
        let frame = Frame {
            run_id: identity.instrument.clone(),
            identity,
            source: SOURCE.into(),
            sequence,
            receive_ns,
            wall_time_ns: receive_ns,
            exchange_time_ns: None,
            evidence_hash: crate::hash(raw),
            facts,
            delivered: None,
            continuous: None,
        };
        engine.apply(Event::EvidenceApplied {
            frame: Box::new(frame),
            applied_ns: apply_ns,
            public_transport: false,
        })
    }
    /// The public connection's evidence ends here: the book is invalid until
    /// a fresh snapshot, for `reason`.
    pub fn disconnect_public(&mut self, engine: &mut Engine, reason: &str) -> Result<()> {
        self.last_public_transport_ns = 0;
        self.market.disconnect();
        engine.apply(Event::BookInvalid {
            reason: reason.into(),
        })?;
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
    /// A decimal string as integer atoms at `decimals` places, rounded half
    /// away from zero when it has more places.
    fn decimal_atoms(text: &str, decimals: u8) -> Result<i64> {
        let (whole, fraction) = text.split_once('.').unwrap_or((text, ""));
        if whole.is_empty()
            || !whole.bytes().all(|b| b.is_ascii_digit())
            || !fraction.bytes().all(|b| b.is_ascii_digit())
        {
            return Err("invalid decimal price".into());
        }
        let places = usize::from(decimals);
        let mut digits = String::with_capacity(whole.len() + places);
        digits.push_str(whole);
        let kept: String = fraction.chars().take(places).collect();
        digits.push_str(&kept);
        digits.extend(std::iter::repeat_n('0', places - kept.len()));
        let mut atoms: i64 = digits.parse().map_err(|_| "decimal price overflow")?;
        if fraction.as_bytes().get(places).is_some_and(|b| *b >= b'5') {
            atoms = atoms.checked_add(1).ok_or("decimal price overflow")?;
        }
        Ok(atoms)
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
    pub fn confirm_order(
        &self,
        engine: &mut Engine,
        command_id: u64,
        raw_status: &[u8],
        query_started_ns: u64,
    ) -> Result<()> {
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
        engine.apply(Event::Receipt(
            receipt.ok_or("status does not prove command; UNKNOWN retained")?,
        ))?;
        let signature = self
            .signature(engine.state(), &[], Some("receipt"))
            .unwrap_or_else(|e| format!("unquantized:{e}"));
        self.observe_model(engine, Some(&signature), engine.state().clock_ns)?;
        Ok(())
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
                let outcome = crate::execution::dispatch(
                    engine,
                    &self.binding,
                    command_id,
                    client,
                    credentials,
                    options,
                    clock,
                )?;
                let signature = self
                    .signature(engine.state(), &[], Some("receipt"))
                    .unwrap_or_else(|e| format!("unquantized:{e}"));
                self.observe_model(engine, Some(&signature), clock.now_ns()?)?;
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

    const SNAPSHOT: &str = include_str!("../../../archive/kraken/protocol/book_snapshot.json");
    const TRADE: &str = include_str!("../../../archive/kraken/protocol/trade.json");
    const TICKER: &str = include_str!("../../../archive/kraken/protocol/ticker.json");
    const MS: u64 = 1_000_000;

    fn delta(i: u64) -> String {
        serde_json::json!({"feed":"book","product_id":"PF_XBTUSD","side":"buy",
            "seq":326_072_249u64 + i,"price":34892.5,"qty":i,"timestamp":1612269825817u64})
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
            "../../../archive/kraken/examples/kraken-service.json"
        ))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let run = |name: &str, kernel_health: bool| {
            let path = dir.path().join(name);
            let mut engine =
                Engine::create(&path, config.core.clone(), config.maximum_record_bytes).unwrap();
            config.binding.bind_engine(&mut engine).unwrap();
            let mut session =
                Session::new(config.binding.clone(), &engine, SupportDomain::default()).unwrap();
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
            "../../../archive/kraken/examples/kraken-service.json"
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
        let mut session =
            Session::new(config.binding.clone(), &engine, SupportDomain::default()).unwrap();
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
mod binance_private_event_tests {
    //! Every documented Binance user-data event, from the official examples
    //! (tests/fixtures/binance/README.md), through `Session::private`.
    //! Offline; documentation samples, not live traffic.
    use super::*;
    use crate::execution::outcome_tests::{POST, attempted_bound, post};
    use serde_json::{Value, json};

    macro_rules! fixture {
        ($name:literal) => {
            include_str!(concat!("../tests/fixtures/binance/", $name, ".json"))
        };
    }

    fn session() -> (tempfile::TempDir, Engine, Session) {
        let (dir, engine, b) = attempted_bound(Venue::Binance, post);
        let session = Session::new(b, &engine, Default::default()).unwrap();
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
