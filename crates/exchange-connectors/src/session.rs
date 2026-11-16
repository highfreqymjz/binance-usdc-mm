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
    engine::{CommandStatus, Engine, Event, Receipt, Work},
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
    /// A public trade held for its own-fill notification (P0-B).
    #[serde(skip)]
    joint: RefCell<Option<JointPending>>,
    /// The trade ids of the frame being observed (B2 association).
    #[serde(skip)]
    frame_trades: RefCell<FrameTrades>,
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
    pub causal_gap: Option<String>,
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
    observation_schema: mm_core::observation::Schema,
    #[serde(default)]
    private_fill_delivery_ns: Option<u64>,
}
/// One batch's model evidence frozen at its arrival (review of #132 P0-B):
/// its released base label and its delivered features, so a deferred batch
/// is later fed exactly what was known when it arrived.
#[derive(Clone)]
struct Frozen {
    base: Option<String>,
    received: mm_core::joint::control::Delivered,
    /// Released as a batch that changed no execution state (its base label
    /// only), whatever the account confirms by the time it is released: a
    /// held trade the private stream has shown produced no own fill.
    no_fill: bool,
    /// A private (account/order) batch.
    private: bool,
}
/// One held item, in arrival order (A1–D2 review, B2): a public trade that
/// could have hit an own order, with its delivery deadline and the venue
/// trade ids it covers, or a batch that arrived behind a held trade.
#[derive(Clone)]
enum Held {
    Trade {
        frozen: Frozen,
        deadline_ns: u64,
        ids: Option<(u64, u64)>,
    },
    Batch(Frozen),
}
/// Every held item, oldest first. Several public trades may be held at
/// once; each own-fill notification is associated with exactly one of them
/// by the venue trade ids.
#[derive(Clone, Default)]
struct JointPending {
    items: Vec<Held>,
}
/// The trade ids of the frame being observed: its public prints (the
/// aggregate's venue trade-id range) and its own fills (venue trade id).
#[derive(Clone, Default)]
struct FrameTrades {
    public: Vec<Option<(u64, u64)>>,
    fills: Vec<u64>,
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
            market,
            fills: FillRegistry::default(),
            model: None,
            decision_shadow: false,
            shadow_proposal: RefCell::new(None),
            reactivation_attempt_ns: std::cell::Cell::new(0),
            joint: RefCell::new(None),
            frame_trades: RefCell::new(FrameTrades::default()),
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
        // Production admission is the Core's (`ModelRelease::admit`, the
        // same check the release was built and verified with). Startup
        // fails closed; it does not install a reduced model or claim that a
        // Recorder is a Decision Shadow.
        if production_admission {
            release.admit()?;
        } else {
            release.validate()?;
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
            private_fill_delivery_ns: release.private_fill_delivery_ns,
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
        release.admit()?;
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
            private_fill_delivery_ns: release.private_fill_delivery_ns,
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
    /// The model's view of one committed batch (or a timer tick).
    ///
    /// Joint own-fill observation (review of #132 P0-B; A1–D2 review, B2):
    /// a public trade can fill own orders before the account hears of it.
    /// With a declared delivery bound, a public trade that could have hit an
    /// own order is held (frozen as it arrived) until its own-fill
    /// notification or its bound; batches behind it are held in order, and
    /// later trades that could fill are held as trades of their own (several
    /// may be pending). A notification is associated with exactly one held
    /// trade by the venue trade ids (an own fill's trade id inside the
    /// aggregate's [first, last] range); held trades before it are released
    /// as trades without own fill (the user stream delivers an account's
    /// fills in matching order: an earlier trade's fill arriving later has
    /// no held trade and is a model fault), then the notified trade with the
    /// execution mode the account confirms (one joint event; the private
    /// batch itself is not a second one). A bound passing releases its trade
    /// without own fill. Explicitly refused (model fault, no silent guess):
    /// a fill matching no held trade or several, one notification filling
    /// several held trades (the mode between them is unobserved), and a
    /// private batch held before the notified trade (its execution change
    /// cannot be ordered against the fill). No economic decision is taken
    /// while a trade is held; the kernel's own protective exits (halts,
    /// deadman, cancels) do not wait on the model. The value lost by waiting
    /// is not certified (NotVerified).
    fn observe_model(
        &self,
        engine: &mut Engine,
        signature: Option<&str>,
        now_ns: u64,
    ) -> Result<()> {
        let Some(config) = &self.model else {
            return Ok(());
        };
        let Some(bound) = config.private_fill_delivery_ns else {
            return self.observe_inner(engine, signature, now_ns, None, true);
        };
        let kinds = signature.map_or("", mm_core::observation::kinds);
        let private_fill = kinds.split('+').any(|k| k == "fill");
        let trades = self.frame_trades.borrow().clone();
        let mut pending = self.joint.borrow_mut().take().unwrap_or_default();
        let fault = |engine: &mut Engine, reason: &str| -> Result<()> {
            if engine.state().continuous_state.is_some() {
                engine.apply(Event::ModelFault {
                    reason: reason.into(),
                })?;
            }
            Ok(())
        };
        let mut notified = false;
        if private_fill {
            let held: Vec<usize> = (0..pending.items.len())
                .filter(|i| matches!(pending.items[*i], Held::Trade { .. }))
                .collect();
            if held.is_empty() {
                return fault(
                    engine,
                    "own fill notified with no held public trade (beyond the declared private delivery bound)",
                );
            }
            let mut matched = std::collections::BTreeSet::new();
            for id in &trades.fills {
                let hits: Vec<usize> = held
                    .iter()
                    .copied()
                    .filter(|i| match &pending.items[*i] {
                        Held::Trade {
                            ids: Some((first, last)),
                            ..
                        } => first <= id && id <= last,
                        _ => false,
                    })
                    .collect();
                match hits.as_slice() {
                    [j] => {
                        matched.insert(*j);
                    }
                    [] if held.len() == 1
                        && matches!(pending.items[held[0]], Held::Trade { ids: None, .. }) =>
                    {
                        matched.insert(held[0]);
                    }
                    _ => {
                        return fault(
                            engine,
                            "own fill cannot be associated with exactly one held public trade",
                        );
                    }
                }
            }
            if trades.fills.is_empty() {
                if held.len() == 1 {
                    matched.insert(held[0]);
                } else {
                    return fault(
                        engine,
                        "own fill without a venue trade id while several public trades are held",
                    );
                }
            }
            if matched.len() != 1 {
                return fault(
                    engine,
                    "one private notification fills several held public trades: the execution mode between them is unobserved",
                );
            }
            let j = *matched.iter().next().ok_or("matched trade")?;
            let rest = pending.items.split_off(j + 1);
            let mut head = std::mem::take(&mut pending.items);
            for item in head.iter_mut().take(j) {
                let frozen = match item {
                    Held::Trade { frozen, .. } | Held::Batch(frozen) => frozen,
                };
                if frozen.private {
                    return fault(
                        engine,
                        "a private batch held before the notified public trade cannot be ordered against its fill",
                    );
                }
                frozen.no_fill = true;
            }
            for item in head {
                let frozen = match item {
                    Held::Trade { frozen, .. } | Held::Batch(frozen) => frozen,
                };
                self.observe_inner(engine, None, now_ns, Some(frozen), false)?;
            }
            pending.items = rest;
            notified = true;
        }
        // Release from the front: batches before the first trade still
        // pending, and trades whose bound passed (no own fill).
        while let Some(front) = pending.items.first() {
            match front {
                Held::Trade { deadline_ns, .. } if now_ns < *deadline_ns => break,
                _ => {}
            }
            let frozen = match pending.items.remove(0) {
                Held::Trade { mut frozen, .. } => {
                    frozen.no_fill = true;
                    frozen
                }
                Held::Batch(frozen) => frozen,
            };
            self.observe_inner(engine, None, now_ns, Some(frozen), false)?;
        }
        let holding = !pending.items.is_empty();
        // The current batch (a notification is folded into its trade).
        if !notified && let Some(s) = signature {
            let label = config.batch_labels.get(s);
            let hit = match label {
                Some(Some(l)) if l.starts_with("tb:") => Some(-1),
                Some(Some(l)) if l.starts_with("ts:") => Some(1),
                _ => None,
            };
            let could_fill = engine.state().continuous_state.is_some()
                && hit.is_some_and(|side| {
                    engine
                        .state()
                        .orders
                        .values()
                        .any(|o| !o.order.terminal && o.order.side == side)
                });
            if could_fill || holding {
                let base = label
                    .ok_or_else(|| {
                        format!("received batch outside released observation schema: {s}")
                    })?
                    .clone();
                let received = contracts::delivered(
                    engine.state(),
                    now_ns,
                    &config.support,
                    config.maximum_market_age_ns,
                )?;
                let frozen = Frozen {
                    base,
                    received,
                    no_fill: false,
                    private: s.starts_with("private/") || kinds.contains("private/"),
                };
                pending.items.push(if could_fill {
                    Held::Trade {
                        frozen,
                        deadline_ns: now_ns.saturating_add(bound),
                        ids: match trades.public.as_slice() {
                            [one] => *one,
                            _ => None,
                        },
                    }
                } else {
                    Held::Batch(frozen)
                });
                *self.joint.borrow_mut() = Some(pending);
                return Ok(());
            }
            return self.observe_inner(engine, signature, now_ns, None, true);
        }
        if holding {
            *self.joint.borrow_mut() = Some(pending);
            return Ok(());
        }
        self.observe_inner(engine, None, now_ns, None, true)
    }
    fn observe_inner(
        &self,
        engine: &mut Engine,
        signature: Option<&str>,
        now_ns: u64,
        frozen: Option<Frozen>,
        decide: bool,
    ) -> Result<()> {
        let Some(config) = &self.model else {
            return Ok(());
        };
        if engine.state().model_fault.is_some() {
            *self.shadow_proposal.borrow_mut() = None;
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
            let received = match &frozen {
                Some(f) => f.received.clone(),
                None => contracts::delivered(
                    engine.state(),
                    now_ns,
                    &config.support,
                    config.maximum_market_age_ns,
                )?,
            };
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
            } else {
                let last = engine
                    .state()
                    .continuous_time
                    .ok_or("posterior time absent")?;
                let base = match (&frozen, signature) {
                    (Some(f), _) => f.base.clone(),
                    (None, Some(s)) => config
                        .batch_labels
                        .get(s)
                        .ok_or_else(|| {
                            format!("received batch outside released observation schema: {s}")
                        })?
                        .clone(),
                    (None, None) => None,
                };
                // The label names the execution change the batch caused, and
                // the flow is the one the last decision left active (the
                // baseline after an intervention, not the initial flow).
                // A held trade released without own fill changed no
                // execution state, whatever the account shows now.
                let label = if frozen.as_ref().is_some_and(|f| f.no_fill) {
                    base.clone()
                } else {
                    artifact.observation_label(engine.state(), base.as_deref())?
                };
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
                    now_ns: Some(now_ns),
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
            if decide
                && engine.state().authority_faults.is_empty()
                && (self.decision_shadow
                    || matches!(
                        engine.next_work(now_ns, id),
                        Ok(Work::DecideContinuous { .. })
                    ))
            {
                use crate::stage_marks::{Mark, stamp};
                if self.decision_shadow {
                    *self.shadow_proposal.borrow_mut() =
                        Some(engine.observe_continuous(received, now_ns)?);
                    stamp(Mark::Qvi);
                    stamp(Mark::Proposal);
                } else {
                    let assessment = engine.assess_continuous(&received, now_ns)?;
                    stamp(Mark::Qvi);
                    if assessment.readiness.admits_send() {
                        engine.decide_continuous(received, now_ns)?;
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
            engine.apply(Event::ModelFault { reason })?;
            if !self.decision_shadow {
                Self::cancel_resting(engine, Self::cancel_ttl_ns(engine, config)?, now_ns)?;
            }
        }
        Ok(())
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
    /// derives itself). Without a model, public evidence is tagged by event kind for discovery;
    /// this is not a fallback allowed in a released trading model.
    fn signature(
        &self,
        before: &mm_core::engine::State,
        facts: &[mm_core::input::Fact],
        kinds: Option<&str>,
    ) -> Result<String> {
        let schema = self.model.as_ref().map(|m| &m.observation_schema);
        #[cfg(feature = "offline-tools")]
        let schema = schema.or_else(|| self.tap.as_ref().and_then(|t| t.schema.as_ref()));
        match schema {
            None => {
                // Without a schema the signature is the fact-type signature,
                // optionally overridden by `kinds` (e.g. a receipt derives its
                // own label). No content needs to be computed.
                match kinds {
                    None => Ok(mm_core::contracts::batch_signature(facts)),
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
        let schema = schema.or_else(|| self.tap.as_ref().and_then(|t| t.schema.as_ref()));
        let (signature, _content) = observation::content(engine.state(), &frame.facts)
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
        let metadata_only = engine.state().public_reconstruction(&frame)?
            || frame.facts.iter().all(|f| {
                matches!(
                    f,
                    mm_core::input::Fact::PublicObservation(_)
                        | mm_core::input::Fact::AuthorityObservation(_)
                )
            });
        let frame_trades = FrameTrades {
            public: frame
                .facts
                .iter()
                .filter_map(|f| match f {
                    mm_core::input::Fact::PublicTrade(t) => Some(t.trade_ids),
                    _ => None,
                })
                .collect(),
            fills: frame
                .facts
                .iter()
                .filter_map(|f| match f {
                    mm_core::input::Fact::Fill { trade, .. } => Some(trade.id),
                    _ => None,
                })
                .collect(),
        };
        let sequence = engine.apply(Event::EvidenceApplied {
            frame: Box::new(frame),
            applied_ns: apply_ns,
            public_transport,
        })?;
        crate::stage_marks::stamp(crate::stage_marks::Mark::Book);
        if private_frame {
            crate::stage_marks::stamp(crate::stage_marks::Mark::Private);
        }
        if metadata_only {
            self.refresh_health(engine, apply_ns)?;
            return Ok(sequence);
        }
        if !repeated {
            #[cfg(feature = "offline-tools")]
            if let Some(tap) = &mut self.tap {
                tap.batches.push(TappedBatch {
                    signature: signature.clone(),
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
            self.refresh_health(engine, apply_ns)?;
            *self.frame_trades.borrow_mut() = frame_trades;
            let observed = self.observe_model(engine, Some(&signature), apply_ns);
            *self.frame_trades.borrow_mut() = FrameTrades::default();
            observed?;
            self.refresh_health(engine, apply_ns)?;
        }
        Ok(sequence)
    }
    /// Commit a validated public rules response or measured server clock.
    /// Neither is a stochastic trade/mark observation or proof of permission.
    pub fn official_at(
        &mut self,
        engine: &mut Engine,
        endpoint: &str,
        raw: &[u8],
        receive_ns: u64,
        wall_time_ns: Option<u64>,
        clock_offset_ms: Option<(i64, i64)>,
    ) -> Result<u64> {
        if endpoint == "/fapi/v1/exchangeInfo" {
            if let Err(reason) = crate::instrument::validate_orders(
                &self.binding,
                raw,
                engine.state().config.maximum_orders,
            ) {
                engine.apply(Event::Trip {
                    reason: "exchange_rules_changed".into(),
                })?;
                return Err(reason);
            }
        } else if endpoint != "/fapi/v1/time" || clock_offset_ms.is_none() {
            return Err("unsupported or unmeasured official response".into());
        }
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
            valid_until_ns: None,
            clock_offset_ms,
        };
        self.canonical(
            engine,
            Frame {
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
        // Check exchange identity before touching parser cursors. Re-delivery
        // after a restart is evidence of transport, not a second market event.
        if let Ok(observation) = self.market.observation(raw) {
            match engine
                .state()
                .public_sources
                .get(observation.stream.source())
                .map_or(Ok(false), |cursor| -> Result<bool> {
                    Ok(cursor.duplicate(&observation)? && !cursor.reconstructs_depth(&observation))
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
        if let Ok(mut observation) = self.market.observation(raw)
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
            let mut historical_facts = self.market.decode_historical_trade(raw, receive_ns)?;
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
            let exchange_time_ns = observation
                .transaction_ms
                .or(observation.event_ms)
                .map(|ms| {
                    ms.checked_mul(1_000_000)
                        .ok_or("exchange timestamp overflow")
                })
                .transpose()?;
            let frame = Frame {
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source,
                sequence,
                receive_ns,
                wall_time_ns: wall_time_ns.unwrap_or(0),
                exchange_time_ns,
                evidence_hash: crate::hash(raw),
                facts: {
                    let mut facts = vec![mm_core::input::Fact::PublicObservation(observation)];
                    facts.append(&mut historical_facts);
                    facts
                },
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
            let Some(mut frame) = next.decode_canonical(raw, receive_ns, &engine.state().book)?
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
        self.private_provenance_at(engine, raw, receive_ns, apply_ns, None)
    }
    pub fn private_provenance_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
        wall_time_ns: Option<u64>,
    ) -> Result<u64> {
        self.binding.check_state(engine.state())?;
        let result = self.private_inner(engine, raw, receive_ns, apply_ns, wall_time_ns);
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
        wall_time_ns: Option<u64>,
    ) -> Result<u64> {
        self.binding.bind_engine(engine)?;
        let evidence = private::decode(&self.binding, raw)?;
        let v = evidence.raw.get("data").unwrap_or(&evidence.raw);
        let source = v["e"].as_str().ok_or("missing private event")?;
        let source = format!("private/{}", source.trim_end_matches("_snapshot"));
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
        let mut seq = result?;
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
            wall_time_ns: 0,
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
        let Some(retained) = engine.state().retained_continuous.clone() else {
            return Ok(false);
        };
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
        let base_record = filtered
            .core_sequence
            .checked_add(1)
            .ok_or("filtered Core watermark overflow")?;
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

        let base = engine.visit_history_after(base_record, |sequence, before, event, after| {
            if matches!(
                event,
                Event::ContractChanged { .. }
                    | Event::InstallContinuous { .. }
                    | Event::ReplaceObservedModel { .. }
            ) {
                return Err("statistical recovery crosses a model/contract replacement".into());
            }
            if matches!(event, Event::Restart) {
                let before_state = before
                    .continuous_state
                    .as_ref()
                    .ok_or("restart boundary lost active statistical state")?;
                if mm_core::joint::controller::fingerprint(before_state)?
                    != mm_core::joint::controller::fingerprint(&retained.information)?
                    || before.continuous_time != Some(retained.model_time)
                    || before.continuous_flow != retained.active_flow
                {
                    return Err("retained snapshot differs from its Core restart boundary".into());
                }
                return Ok(());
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
            artifact.value.domain.weights(&next)?;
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
        })?;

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
        artifact.value.domain.weights(&information)?;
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
