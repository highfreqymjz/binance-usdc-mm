//! Atomic adapter-to-core ingest and one-step scheduler integration. Model work
//! is returned to the shared controller; the adapter never invents proposals.
use crate::{
    Result,
    execution::Binding,
    market::MarketAdapter,
    model_lifecycle::Policy as LifecyclePolicy,
    private,
};
use mm_core::{
    engine::{DecisionRecord, Engine, Event, Receipt, ReceiptOutcome, Work},
    handoff::Outcome,
    input::Frame,
    joint::control::{Action, OrderKey},
    orders::Pending,
};
use serde::Serialize;
use std::{cell::RefCell, collections::BTreeMap};
#[derive(Clone)]
pub struct Session {
    pub binding: Binding,
    last_private_transport_ns: u64,
    last_public_transport_ns: u64,
    last_public_connection: Option<u32>,
    /// The public transport epoch the journal held when this session began.
    public_epoch: u64,
    private_epoch: u64,
    last_private_connection: Option<u32>,
    market: MarketAdapter,
    last_managed_trade_ms: Option<u64>,
    /// The lifecycle's protection policy for the installed model.
    model: Option<ModelConfig>,
    /// Set only by the dedicated daemon entry point, never by service JSON.
    decision_shadow: bool,
    /// The daemon reviews economics after its ordered ingress batch drains.
    defer_economic_review: bool,
    pending_review_source: Option<String>,
    account_observation: bool,
    /// Decision notes drained by the daemon into the run log.
    decision_notes: RefCell<Vec<DecisionNote>>,
    diagnostic_cut: std::cell::Cell<Option<(u64, u64)>>,
    economic_blocker: RefCell<Option<String>>,
    request_diagnostic_counts: std::cell::Cell<RequestDiagnosticCounts>,
    /// Decisions evaluated, those that chose a candidate, those that ended
    /// Unknown, and evaluations refused before a record was committed.
    decisions: std::cell::Cell<u64>,
    economic_candidates: std::cell::Cell<u64>,
    decisions_chosen: std::cell::Cell<u64>,
    decisions_unknown: std::cell::Cell<u64>,
    decision_refusals: std::cell::Cell<u64>,
    /// The previous run stopped cleanly: a complete reconciliation also
    /// clears the `shutdown_requested` halt it left. Set at startup only,
    /// and dropped when this run's own shutdown begins.
    clear_shutdown_on_reconcile: bool,
    /// An operator handed a watchdog takeover back to this primary
    /// (`handback.json`, checked at resume): a complete reconciliation also
    /// clears the takeover and the previous process's driver failure.
    clear_takeover_on_reconcile: bool,
    /// Whether a complete reconciliation also clears the server clock halt
    /// (`clock_check::SERVER_CLOCK_HALT`). Off by default; the driver turns
    /// it on only in a run that measured the clock in bounds at its start
    /// and has not latched the halt itself.
    clear_clock_halt_on_reconcile: bool,
    /// The driver saw the independent watchdog ready on this turn: a
    /// complete reconciliation may then release `watchdog_unavailable`.
    clear_watchdog_halt_on_reconcile: bool,
    /// The bound fee schedule expired during this run
    /// (`expire_fee_schedule`): no quote is decided again until a restart.
    fee_schedule_expired: Option<String>,
}
/// One decision the session took or refused, for the run log.
#[derive(Clone, Debug, Serialize)]
pub struct DecisionNote {
    pub sequence: u64,
    pub wal_sequence: u64,
    pub now_ns: u64,
    pub trigger: Option<String>,
    pub elapsed_ns: u64,
    pub record: Option<DecisionRecord>,
    pub refusal: Option<String>,
    pub request_diagnostic: Option<RequestDiagnostic>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RequestDiagnostic {
    pub proposals: Vec<RequestDiagnosticProposal>,
    pub proposal_refusal: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct RequestDiagnosticProposal {
    pub command_id: u64,
    pub request: Option<crate::execution::WireRequest>,
    pub admission_refusal: Option<String>,
    pub encoding_refusal: Option<String>,
    /// None means the committed private account cannot establish funding.
    pub funding_refused: Option<bool>,
    pub funding_unknown_reason: Option<String>,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct RequestDiagnosticCounts {
    pub encoded_requests: u64,
    pub funding_refusals: u64,
    pub proposal_refusals: u64,
    pub encoding_refusals: u64,
}

pub(crate) struct LearningReceipt<'a> {
    pub applied_state: &'a mm_core::engine::State,
    pub frame: &'a Frame,
    pub training_exclusion: Option<String>,
    pub apply_ns: u64,
    pub causal_gap: Option<String>,
    pub record_sequence: u64,
}
/// The batch carries no new model sample: a reconstruction of depth already
/// seen, a historical observation, or nothing but source metadata.
fn metadata_only(before: &mm_core::engine::State, frame: &Frame) -> Result<bool> {
    Ok(before.public_reconstruction(frame)?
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
        }))
}
fn training_exclusion(
    unsupported_query: bool,
    metadata_only: bool,
    frame: &Frame,
) -> Option<String> {
    if unsupported_query {
        Some("historical query lacks a joint observation contract".into())
    } else if frame.is_funding_cash_batch() {
        Some("settled funding is ledger evidence without a qualified receipt likelihood".into())
    } else if metadata_only {
        Some("metadata or historical reconstruction is not a new model sample".into())
    } else {
        None
    }
}
fn causal_gap(after: &mm_core::engine::State) -> Option<String> {
    after
        .public_sources
        .iter()
        .find(|(_, cursor)| cursor.identified_gap())
        .map(|(source, cursor)| format!("{source}: {:?}", cursor.gap))
}
impl<'a> LearningReceipt<'a> {
    pub(crate) fn observes_history_frame(frame: &Frame) -> bool {
        !frame.source.starts_with("private/") && frame.source != "public/transport"
    }

    /// Reconstruct a Learner observation from one committed EvidenceApplied record.
    pub(crate) fn from_history(
        before: &'a mm_core::engine::State,
        frame: &'a Frame,
        apply_ns: u64,
        after: &'a mm_core::engine::State,
        record_sequence: u64,
    ) -> Result<Option<Self>> {
        // The own-order learner consumes private facts separately.
        if !Self::observes_history_frame(frame) {
            return Ok(None);
        }
        Ok(Some(Self {
            applied_state: after,
            frame,
            training_exclusion: training_exclusion(
                unsupported_query(before, frame),
                metadata_only(before, frame)?,
                frame,
            ),
            apply_ns,
            causal_gap: causal_gap(after),
            record_sequence,
        }))
    }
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

#[derive(Clone)]
struct ModelConfig {
    cancel_ttl_ns: Option<u64>,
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
                && !frame.is_funding_cash_batch()
        }
        _ => false,
    }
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
            public_epoch: engine
                .state()
                .source_epochs
                .get("public/transport")
                .copied()
                .unwrap_or(0),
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
            last_managed_trade_ms: None,
            model: None,
            decision_shadow: false,
            defer_economic_review: false,
            pending_review_source: None,
            account_observation: false,
            decision_notes: RefCell::new(Vec::new()),
            diagnostic_cut: std::cell::Cell::new(None),
            economic_blocker: RefCell::new(None),
            request_diagnostic_counts: std::cell::Cell::new(RequestDiagnosticCounts::default()),
            decisions: std::cell::Cell::new(0),
            economic_candidates: std::cell::Cell::new(0),
            decisions_chosen: std::cell::Cell::new(0),
            decisions_unknown: std::cell::Cell::new(0),
            decision_refusals: std::cell::Cell::new(0),
            clear_shutdown_on_reconcile: false,
            clear_takeover_on_reconcile: false,
            clear_clock_halt_on_reconcile: false,
            clear_watchdog_halt_on_reconcile: false,
            fee_schedule_expired: None,
        })
    }
    fn public_shadow(&self) -> bool {
        self.decision_shadow && !self.account_observation
    }

    pub(crate) fn configure_shadow(&mut self, decision_shadow: bool, account_observation: bool) {
        self.decision_shadow = decision_shadow;
        self.account_observation = account_observation;
    }
    pub(crate) fn defer_economic_review(&mut self) {
        self.defer_economic_review = true;
    }
    pub(crate) fn take_decision_notes(&mut self) -> impl Iterator<Item = DecisionNote> + '_ {
        self.decision_notes.get_mut().drain(..)
    }
    /// Decisions evaluated, chosen, Unknown and refused since the session started.
    pub fn decision_counts(&self) -> (u64, u64, u64, u64) {
        (
            self.decisions.get(),
            self.decisions_chosen.get(),
            self.decisions_unknown.get(),
            self.decision_refusals.get(),
        )
    }

    pub fn request_diagnostic_counts(&self) -> RequestDiagnosticCounts {
        self.request_diagnostic_counts.get()
    }

    /// Live nonbaseline economic candidates evaluated by Trader this session.
    pub fn economic_candidates(&self) -> u64 {
        self.economic_candidates.get()
    }

    pub(crate) fn clear_model(&mut self) {
        self.model = None;
    }
    /// The lifecycle's protection policy for the installed model.
    pub(crate) fn configure_model(&mut self, policy: &LifecyclePolicy) {
        self.model = Some(ModelConfig {
            cancel_ttl_ns: policy.recovery.as_ref().map(|r| r.cancel_ttl_ns),
        });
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
        let trigger = self.pending_review_source.take();
        self.observe_model(engine, trigger.as_deref(), now_ns, true)?;
        self.refresh_health(engine, now_ns)
    }



    fn record_statistical_unknown(&self, engine: &Engine, trigger: Option<&str>, now_ns: u64, reason: &str) {
        self.record_unknown_with_prefix(engine, trigger, now_ns, "", reason);
    }

    fn record_unknown_with_prefix(&self, engine: &Engine, trigger: Option<&str>, now_ns: u64, prefix: &str, reason: &str) {
        self.decisions_unknown.set(self.decisions_unknown.get().saturating_add(1));
        // Count every blocked review, but emit a note only on a dependency
        // transition. Diagnostics and independent protection still run.
        let mut blocker = self.economic_blocker.borrow_mut();
        if blocker.as_deref().and_then(|message| message.strip_prefix(prefix)) == Some(reason) {
            return;
        }
        let message = format!("{prefix}{reason}");
        *blocker = Some(message.clone());
        self.decision_notes.borrow_mut().push(DecisionNote {
            sequence: engine.state().sequence,
            wal_sequence: engine.wal_sequence(),
            now_ns,
            trigger: trigger.map(str::to_owned),
            elapsed_ns: 0,
            record: None,
            refusal: Some(message),
            request_diagnostic: None,
        });
    }

    /// The decision at this cut (final design §9, §14.2, §14.3): protection
    /// first, then the controller when a review is due. The decision is a
    /// journaled record; a refusal is a note, never a fabricated action.
    fn observe_model(
        &self,
        engine: &mut Engine,
        trigger: Option<&str>,
        now_ns: u64,
        evaluate_economics: bool,
    ) -> Result<()> {
        if self.decision_shadow && evaluate_economics {
            let state = engine.state();
            let cut = (state.book.epoch, state.book.sequence);
            if self.diagnostic_cut.get() != Some(cut) {
                self.diagnostic_cut.set(Some(cut));
                let started = std::time::Instant::now();
                let diagnostic = match state.diagnostic_posts(now_ns) {
                    Ok(proposals) => {
                        let mut diagnostic = RequestDiagnostic {
                            proposals: Vec::with_capacity(proposals.len()),
                            proposal_refusal: None,
                        };
                        for (command, refusal, funding_refused) in proposals {
                            let (funding_refused, funding_unknown_reason) = match funding_refused {
                                Ok(refused) => (Some(refused), None),
                                Err(reason) => (None, Some(reason)),
                            };
                            let (request, encoding_refusal) = match crate::execution::preview(&self.binding, state, &command) {
                                Ok(request) => (Some(request), None),
                                Err(reason) => (None, Some(reason)),
                            };
                            diagnostic.proposals.push(RequestDiagnosticProposal {
                                command_id: command.id, request, encoding_refusal,
                                admission_refusal: refusal, funding_refused, funding_unknown_reason,
                            });
                        }
                        diagnostic
                    }
                    Err(reason) => RequestDiagnostic {
                        proposals: Vec::new(), proposal_refusal: Some(reason),
                    },
                };
                let mut counts = self.request_diagnostic_counts.get();
                counts.encoded_requests += diagnostic.proposals.iter().filter(|proposal| proposal.request.is_some()).count() as u64;
                counts.funding_refusals += diagnostic.proposals.iter().filter(|proposal| proposal.funding_refused == Some(true)).count() as u64;
                counts.proposal_refusals += u64::from(diagnostic.proposal_refusal.is_some());
                counts.encoding_refusals += diagnostic.proposals.iter().filter(|proposal| proposal.encoding_refusal.is_some()).count() as u64;
                self.request_diagnostic_counts.set(counts);
                self.decision_notes.borrow_mut().push(DecisionNote {
                    sequence: state.sequence, wal_sequence: engine.wal_sequence(), now_ns, trigger: trigger.map(str::to_owned),
                    elapsed_ns: u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX),
                    record: None, refusal: None, request_diagnostic: Some(diagnostic),
                });
            }
        }
        let Some(config) = &self.model else {
            if evaluate_economics {
                self.record_statistical_unknown(engine, trigger, now_ns, "Unknown: model lifecycle is unavailable");
            }
            return Ok(());
        };
        if engine.state().model.is_none() {
            if evaluate_economics {
                self.record_statistical_unknown(engine, trigger, now_ns, "Unknown: no installed market and execution model");
            }
            return Ok(());
        }
        let cancel_ttl_ns = Self::cancel_ttl_ns(engine, config)?;
        engine.configure_feedback_protection(cancel_ttl_ns, now_ns)?;
        let state = engine.state();
        if let Some(reason) = state.model_fault.as_deref().or(state.model_unavailable.as_deref())
            .or(self.fee_schedule_expired.as_deref())
        {
            if evaluate_economics {
                self.record_unknown_with_prefix(engine, trigger, now_ns, "Unknown: ", reason);
            }
            if !self.decision_shadow {
                engine.prepare_protective_cancels(cancel_ttl_ns, now_ns)?;
            }
            return Ok(());
        }
        if state.control.is_none() && state.active_identification_scope(now_ns).is_none() {
            if evaluate_economics {
                self.record_statistical_unknown(engine, trigger, now_ns, "Unknown: no applicable economic control snapshot");
            }
            // No valid snapshot: resting orders stay while the independent
            // risk check admits their reachable exposure (§14.3).
            if !self.decision_shadow
                && state.active_orders().len() != 0
                && state.check_risk(now_ns).is_err()
            {
                engine.prepare_protective_cancels(cancel_ttl_ns, now_ns)?;
            }
            return Ok(());
        }
        if !state.authority_faults.is_empty() {
            if evaluate_economics {
                self.record_statistical_unknown(engine, trigger, now_ns,
                    &format!("Unknown: authority facts unavailable: {:?}", state.authority_faults));
            }
            if !self.decision_shadow {
                engine.prepare_protective_cancels(cancel_ttl_ns, now_ns)?;
            }
            return Ok(());
        }
        let inactive_publication = evaluate_economics
            && state.control.as_ref().is_some_and(|control| !control.covers(now_ns))
            && state.active_identification_scope(now_ns).is_none();
        if !evaluate_economics || inactive_publication {
            if inactive_publication {
                self.record_statistical_unknown(engine, trigger, now_ns,
                    "Unknown: local operating publication expired or not yet active");
            }
            if !self.decision_shadow
                && state.active_orders().len() != 0
                && state.check_risk(now_ns).is_err()
            {
                engine.prepare_protective_cancels(cancel_ttl_ns, now_ns)?;
            }
            return Ok(());
        }
        self.economic_blocker.borrow_mut().take();
        let due = if self.decision_shadow {
            if self.public_shadow() && !state.public_shadow_halts_clear() {
                return Ok(());
            }
            now_ns >= state.decision_review_at(now_ns)?
        } else {
            let id = state.next_command_id()?;
            matches!(engine.next_work(now_ns, id), Ok(Work::Decide { .. }))
        };
        if !due || now_ns >= engine.state().risk_send_deadline_ns()? {
            return Ok(());
        }
        let started = std::time::Instant::now();
        crate::stage_marks::stamp(crate::stage_marks::Mark::Observe);
        let sequence = engine.state().sequence;
        let result = engine.decide(now_ns, !self.decision_shadow, crate::model_lifecycle::resource_pressure::check_solver_memory);
        let elapsed_ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let mut note = DecisionNote {
            sequence,
            wal_sequence: engine.wal_sequence(),
            now_ns,
            trigger: trigger.map(str::to_owned),
            elapsed_ns,
            record: None,
            refusal: None,
            request_diagnostic: None,
        };
        match result {
            Ok(record) => {
                crate::stage_marks::stamp(crate::stage_marks::Mark::Decide);
                self.decisions.set(self.decisions.get() + 1);
                if !record.decision.identification {
                    self.economic_candidates.set(self.economic_candidates.get().saturating_add(
                        record.decision.evaluated.len().saturating_sub(1) as u64,
                    ));
                }
                match record.decision.choice {
                    mm_core::control::select::Choice::Candidate(_) => {
                        self.decisions_chosen.set(self.decisions_chosen.get() + 1);
                        if !record.plan.commands.is_empty() {
                            crate::stage_marks::stamp(crate::stage_marks::Mark::Plan);
                            crate::stage_marks::stamp(crate::stage_marks::Mark::Admit);
                        }
                    }
                    mm_core::control::select::Choice::Unknown(_) => {
                        self.decisions_unknown.set(self.decisions_unknown.get() + 1);
                    }
                    mm_core::control::select::Choice::Baseline => {}
                }
                note.record = Some(record);
            }
            Err(reason) => {
                self.decision_refusals.set(self.decision_refusals.get() + 1);
                if reason.starts_with("Unknown:") {
                    self.decisions_unknown.set(self.decisions_unknown.get().saturating_add(1));
                }
                // A record that cannot bind the cut is a kernel fault; every
                // other refusal (coverage, support, warm-up, account facts)
                // leaves the state as it is and is reported.
                if reason.starts_with("decision does not bind") || reason.starts_with("control snapshot belongs") {
                    engine.apply(Event::ModelFault { reason: reason.clone() })?;
                }
                if !self.decision_shadow
                    && engine.state().active_orders().len() != 0
                    && engine.state().check_risk(now_ns).is_err()
                {
                    engine.prepare_protective_cancels(cancel_ttl_ns, now_ns)?;
                }
                note.refusal = Some(reason);
            }
        }
        self.decision_notes.borrow_mut().push(note);
        Ok(())
    }
    fn cancel_ttl_ns(engine: &Engine, config: &ModelConfig) -> Result<u64> {
        match config.cancel_ttl_ns {
            Some(ttl) => Ok(ttl),
            None => engine
                .state()
                .config
                .safety_policy
                .health_ttl_ms
                .checked_mul(1_000_000)
                .ok_or_else(|| "health ttl overflow".into()),
        }
    }
    /// Production adapters use this shared boundary.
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
        // Query timing is exogenous. A Funding-only batch carries the
        // booked amounts. Empty pages and unsupported cash or order batches
        // do not certify absence of unreported fills.
        let unsupported_query = unsupported_query(engine.state(), &frame);
        if unsupported_query {
            Self::suspend_query_model(
                engine,
                "historical account query lacks a joint observation contract",
            )?;
        }
        let metadata_only = metadata_only(engine.state(), &frame)?;
        let trigger = frame.source.clone();
        let sequence = engine.apply(Event::EvidenceApplied {
            frame: Box::new(frame),
            applied_ns: apply_ns,
            public_transport,
        })?;
        crate::stage_marks::stamp(crate::stage_marks::Mark::Book);
        if private_frame {
            crate::stage_marks::stamp(crate::stage_marks::Mark::Private);
        }
        if metadata_only || unsupported_query {
            self.refresh_health(engine, apply_ns)?;
            return Ok(sequence);
        }
        self.refresh_health(engine, apply_ns)?;
        if self.defer_economic_review {
            self.pending_review_source = Some(trigger);
            self.observe_model(engine, None, apply_ns, false)?;
        } else {
            self.observe_model(engine, Some(&trigger), apply_ns, true)?;
        }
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
        self.public_sampled_provenance_at(
            engine,
            raw,
            receive_ns,
            apply_ns,
            connection,
            wall_time_ns,
            None,
        )
    }
    pub(crate) fn public_sampled_provenance_at(
        &mut self,
        engine: &mut Engine,
        raw: &[u8],
        receive_ns: u64,
        apply_ns: u64,
        connection: Option<u32>,
        wall_time_ns: Option<u64>,
        sampled_receive_ns: Option<u64>,
    ) -> Result<Option<u64>> {
        if sampled_receive_ns.is_some_and(|sampled| sampled > receive_ns) {
            return Err("sampled public receive time exceeds the ordered receipt time".into());
        }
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
        let observation = self.market.observation(&packet).map(|mut observation| {
            observation.connection = connection;
            observation.sampled_receive_ns = sampled_receive_ns;
            observation.environment = connection.map(|_| self.binding.environment.as_str().into());
            observation
        });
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
            };
            let result = self.apply_frame(engine, frame, apply_ns, false);
            if let Err(reason) = &result {
                engine.apply(Event::ModelFault {
                    reason: reason.clone(),
                })?;
            } else if engine.state().market.is_some()
                && engine.state().model_unavailable.is_none()
                // A print older than the source's declared history origin
                // (`PublicCursor::rebase_origin`) precedes the posterior's
                // own prior: it is history evidence, not a hole in what the
                // posterior was conditioned on.
                && engine
                    .state()
                    .public_sources
                    .get(mm_core::input::PublicStream::AggregateTrade.source())
                    .is_none_or(|cursor| {
                        cursor.gap != Some(mm_core::input::PublicGap::InitialHistory)
                    })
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
            // Canonical facts, including BookInvalid, must reach the durable
            // core even when the statistical observation is unsupported. A
            // frame without Delivered remains a canonical-only frame.
            // Commit adapter cursors only after the core accepts the frame.
            let (source, sequence, hash) = (
                frame.source.clone(),
                frame.sequence,
                frame.evidence_hash.clone(),
            );
            let result = self.apply_frame(engine, frame, apply_ns, true);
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
        &self,
        state: &mm_core::engine::State,
        evidence: &private::PrivateEvidence,
        receive_ns: u64,
    ) -> Result<private::FillBatch> {
        let v = evidence.raw.get("data").unwrap_or(&evidence.raw);
        let mut batch = private::stage_fills(&self.binding, state, &evidence.fills)?;
        // Keep the terminal in the very same canonical/WAL transaction as
        // its last TRADE. The joint law consumes one notification, not two
        // independent hazards; the ledger still books only the actual fill.
        if v["e"] == "ORDER_TRADE_UPDATE" {
            if v["o"]["x"] == "AMENDMENT" {
                let raw_id = v["o"]["M"]
                    .as_u64()
                    .or_else(|| v["o"]["M"].as_str()?.parse().ok())
                    .ok_or("amendment lacks modifyId")?;
                let observed = evidence.orders.first().ok_or("amendment lacks order state")?;
                if evidence.orders.len() != 1 {
                    return Err("amendment has ambiguous order state".into());
                }
                let order_id = observed
                    .client_id
                    .as_deref()
                    .and_then(|client_id| self.binding.order_id(client_id).ok())
                    .ok_or("amendment has unknown client order identity")?;
                let intent = state.commands.get(&raw_id).ok_or("unknown amendment modifyId")?;
                let (key, new_generation, expected_price, expected_total) = match &intent.command.action {
                    Action::Amend { key, new_generation, price, total_lots } => (
                        key,
                        *new_generation,
                        price.checked_mul(self.binding.contract.units().tick).ok_or("amendment price overflow")?,
                        total_lots.checked_mul(self.binding.contract.units().lot).ok_or("amendment quantity overflow")?,
                    ),
                    _ => return Err("modifyId identifies a non-amendment command".into()),
                };
                let effective_ms = v["o"]["T"].as_u64().ok_or("amendment lacks transaction time")?;
                let current_generation = state.orders.get(&order_id).ok_or("unknown amended order")?.generation;
                let unresolved = matches!(
                    intent.status,
                    mm_core::engine::CommandStatus::Attempted
                        | mm_core::engine::CommandStatus::Unknown
                );
                let confirmed_replay = intent.status == mm_core::engine::CommandStatus::Confirmed
                    && intent.receipt.as_ref().is_some_and(|receipt| {
                        receipt.outcome == ReceiptOutcome::Accepted
                            && receipt.effective_ms.is_none_or(|time| time == effective_ms)
                    })
                    && current_generation == new_generation;
                if key.id != order_id
                    || unresolved && key.generation != current_generation
                    || new_generation <= key.generation
                    || !unresolved && !confirmed_replay
                    || observed.total != expected_total
                    || observed.price != Some(expected_price)
                {
                    return Err("amendment event conflicts with durable command".into());
                }
                let needs_effective_time = confirmed_replay
                    && intent.receipt.as_ref().is_some_and(|receipt| receipt.effective_ms.is_none());
                if unresolved || needs_effective_time {
                    batch.facts.push(mm_core::input::Fact::Receipt(Receipt {
                        command_id: raw_id,
                        outcome: ReceiptOutcome::Accepted,
                        total: observed.total,
                        filled: observed.filled,
                        terminal: observed.terminal,
                        effective_ms: Some(effective_ms),
                        evidence: evidence.evidence_hash.clone(),
                    }));
                }
            } else if v["o"]["x"] == "NEW" && v["o"]["X"] == "NEW" {
                let observed = evidence.orders.first().ok_or("new order event lacks order state")?;
                if evidence.orders.len() != 1 {
                    return Err("new order event has ambiguous order state".into());
                }
                if let Some(order_id) = observed.client_id.as_deref()
                    .and_then(|client_id| self.binding.order_id(client_id).ok())
                {
                    let mut matching = state.order_generation_commands(order_id).filter(|intent| {
                        (matches!(intent.status,
                            mm_core::engine::CommandStatus::Attempted
                                | mm_core::engine::CommandStatus::Unknown)
                            || intent.status == mm_core::engine::CommandStatus::Confirmed
                                && intent.receipt.as_ref().is_some_and(|receipt| {
                                    receipt.outcome == ReceiptOutcome::Accepted
                                }))
                            && matches!(&intent.command.action, Action::Post { key, .. } if key.id == order_id)
                    });
                    if let Some(intent) = matching.next() {
                        if matching.next().is_some() {
                            return Err("new order event matches multiple attempted posts".into());
                        }
                        let (command_id, side, price, lots) = match &intent.command.action {
                            Action::Post { side, price, lots, .. } => (intent.command.id, *side,
                                price.checked_mul(self.binding.contract.units().tick).ok_or("new order price overflow")?,
                                lots.checked_mul(self.binding.contract.units().lot).ok_or("new order quantity overflow")?),
                            _ => return Err("new order event matched a non-post command".into()),
                        };
                        if observed.side != i64::from(side) || observed.price != Some(price) || observed.total != lots {
                            return Err("new order event conflicts with attempted post".into());
                        }
                        let effective_ms = v["o"]["T"].as_u64().ok_or("new order event lacks transaction time")?;
                        batch.facts.push(mm_core::input::Fact::Receipt(Receipt {
                            command_id,
                            outcome: ReceiptOutcome::Accepted,
                            total: observed.total,
                            filled: observed.filled,
                            terminal: observed.terminal,
                            effective_ms: Some(effective_ms),
                            evidence: evidence.evidence_hash.clone(),
                        }));
                    }
                }
            }
            let status = v["o"]["X"].as_str().ok_or("private order status absent")?;
            if matches!(
                status,
                "FILLED" | "CANCELED" | "EXPIRED" | "EXPIRED_IN_MATCH" | "REJECTED"
            ) {
                let event_ms = v["o"]["T"].as_u64().ok_or("terminal lacks transaction time")?;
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
                    let cancelled_amendment = correlated_cancelled_amendment(
                        &self.binding,
                        state,
                        receive_ns,
                        evidence,
                    )?;
                    let generation = if cancelled_amendment.is_some() {
                        Some(managed.generation)
                    } else {
                        private::order_generation(state, id, event_ms, None)
                    };
                    let Some(generation) = generation else {
                        batch.requires_account_refresh = true;
                        continue;
                    };
                    if generation != managed.generation {
                        batch.requires_account_refresh = true;
                        continue;
                    }
                    let mut receipts =
                        state
                            .attempted_commands_for_order(id)
                            .filter_map(|command_id| {
                                let intent = state.commands.get(&command_id)?;
                                if matches!(intent.command.action, Action::Amend { .. }) {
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
                        if let Some((command_id, total, filled)) = cancelled_amendment {
                            receipt = Some(Receipt {
                                command_id,
                                outcome: ReceiptOutcome::AmendCancelled,
                                total,
                                filled,
                                terminal: true,
                                effective_ms: None,
                                evidence: evidence.evidence_hash.clone(),
                            });
                        }
                    }
                    if status == "REJECTED" {
                        if let Some(receipt) = &mut receipt {
                            receipt.outcome = ReceiptOutcome::Rejected;
                        }
                    }
                    batch.facts.push(mm_core::input::Fact::OrderTerminal {
                        order: OrderKey {
                            id,
                            generation,
                        },
                        total: observed.total,
                        filled: observed.filled,
                        status: status.into(),
                        receipt,
                    });
                }
            }
        }
        Ok(batch)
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
        let private::FillBatch {
            facts,
            external,
            requires_account_refresh: terminal_generation_unknown,
        } = self.private_facts(engine.state(), &evidence, receive_ns)?;
        let event = v["e"].as_str();
        let foreign_contract_event = private::is_foreign_trade_event(
            &evidence.raw,
            &self.binding.contract.identity.instrument,
        );
        let paired_account = event == Some("ACCOUNT_UPDATE")
            && v["T"]
                .as_u64()
                .is_some_and(|t| Some(t) == self.last_managed_trade_ms)
            && crate::binance_account::corroborates_fill(&self.binding, engine.state(), v)
                .unwrap_or(false);
        let last_managed_trade_ms = evidence
            .fills
            .first()
            .filter(|f| external == 0 && f.fee.is_some() && evidence.fills.len() == 1)
            .map(|f| f.event_ms);
        // The fill classifier cannot see an external resting order before its
        // first execution. A namespace match alone is not proof of ownership.
        let unknown_order = evidence.orders.iter().any(|order| {
            order
                .client_id
                .as_deref()
                .and_then(|client| self.binding.order_id(client).ok())
                .is_none_or(|id| !engine.state().orders.contains_key(&id))
        });
        let requires_account_refresh = terminal_generation_unknown
            || foreign_contract_event || external > 0 || unknown_order
            || matches!(
                event,
                Some("MARGIN_CALL" | "ACCOUNT_CONFIG_UPDATE")
            ) || (event == Some("ACCOUNT_UPDATE") && !paired_account);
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
        };
        let source = frame.source.clone();
        let evidence_hash = frame.evidence_hash.clone();
        let result = self.canonical(engine, frame, apply_ns);
        let committed = engine
            .state()
            .source_sequences
            .get(&source)
            .is_some_and(|(s, h)| *s == sequence && *h == evidence_hash);
        if committed {
            // A post-commit model or health error cannot roll back the facts.
            self.last_managed_trade_ms = last_managed_trade_ms;
            self.last_private_transport_ns = receive_ns;
        }
        result
    }
    pub fn disconnect(&mut self, engine: &mut Engine, private: bool) -> Result<()> {
        self.binding.bind_engine(engine)?;
        if private {
            self.last_managed_trade_ms = None;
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
        if engine.state().market.is_some() && engine.state().model_unavailable.is_none() {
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
                    // Connection numbers restart with the process; the
                    // epoch continues above the one the journal holds.
                    self.public_epoch
                        .checked_add(self.last_public_connection.map_or(0, |c| u64::from(c) + 1))
                        .ok_or("public transport epoch overflow")?
                        .max(1)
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
    pub(crate) fn apply_history(
        &mut self,
        engine: &mut Engine,
        fills: &[private::Fill],
        evidence_hash: &str,
        mut extra: Vec<mm_core::input::Fact>,
        now_ns: u64,
    ) -> Result<u64> {
        self.binding.bind_engine(engine)?;
        let private::FillBatch {
            mut facts,
            external,
            ..
        } = private::stage_fills(&self.binding, engine.state(), fills)?;
        let carried_facts = !extra.is_empty();
        extra.retain(|fact| match fact {
            mm_core::input::Fact::Cash {
                id,
                delta,
                residual,
                capital,
                ..
            } => engine.state().ledger.recorded_cash(id) != Some((*delta, *residual, *capital)),
            _ => true,
        });
        if carried_facts && extra.is_empty() && fills.is_empty() {
            return Ok(engine.state().sequence);
        }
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
                evidence_hash: evidence_hash.to_owned(),
                facts,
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
        Ok(sequence)
    }
    /// Preserve the original posterior before a query changes canonical facts.
    /// Query timing is neither a spontaneous notification hazard nor proof
    /// of no fill; a later timer cannot repair that missing observation law.
    fn suspend_query_model(engine: &mut Engine, reason: &str) -> Result<()> {
        if engine.state().market.is_some()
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
    /// See `clear_takeover_on_reconcile`.
    pub fn set_clear_takeover_on_reconcile(&mut self, clear: bool) {
        self.clear_takeover_on_reconcile = clear;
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
        if state.model_fault.is_none() && state.model.is_some() && state.market.is_some() {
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
    /// See `clear_watchdog_halt_on_reconcile`.
    pub fn set_clear_watchdog_halt_on_reconcile(&mut self, clear: bool) {
        self.clear_watchdog_halt_on_reconcile = clear;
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
        if self.clear_takeover_on_reconcile {
            halts.extend([
                mm_core::engine::WATCHDOG_TAKEOVER_HALT,
                mm_core::engine::SHUTDOWN_HALT,
                "driver_failure",
            ]);
        }
        if self.clear_clock_halt_on_reconcile {
            halts.push(crate::clock_check::SERVER_CLOCK_HALT);
        }
        if self.clear_watchdog_halt_on_reconcile {
            halts.push("watchdog_unavailable");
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
    for command_id in state.attempted_commands_for_order(order_id) {
        let intent = state
            .commands
            .get(&command_id)
            .ok_or("missing amendment attempt")?;
        if intent.request_serial.is_none()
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
