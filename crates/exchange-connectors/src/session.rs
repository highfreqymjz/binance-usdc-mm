//! Atomic adapter-to-core ingest and one-step scheduler integration. Model work
//! is returned to the shared controller; the adapter never invents proposals.
use crate::{
    Result,
    execution::Binding,
    market::MarketAdapter,
    model_lifecycle::Policy as LifecyclePolicy,
    private,
    protocol::market::{Content, Event as PublicEvent, PublicFrame},
};
use mm_core::{
    engine::{DecisionRecord, Engine, Event, Receipt, ReceiptOutcome, Work},
    input::Frame,
    joint::control::{Action, OrderKey},
    orders::Pending,
};
use serde::Serialize;
use std::cell::RefCell;

/// Process-scoped, one-way inhibition of strategy orders. Recovery, cancellation,
/// independent protection and reconciliation must remain available.
pub(crate) fn quote_read_only() -> bool {
    static DISABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *DISABLED.get_or_init(|| std::env::var_os("MM_QUOTE_READ_ONLY").is_some())
}

#[derive(Clone,Copy)]
struct BookingCut {
    transaction_ms: u64,
    booking: u64,
    position: i64,
    trade: u64,
    cash_events: usize,
}

impl BookingCut {
    fn current(self, state: &mm_core::engine::State) -> bool {
        state.operating_ledger.last_booking_sequence() == Some(self.booking)
            && state.ledger.position == self.position && state.position_confirmed
            && state.ledger.cash_event_count() == self.cash_events
            && state.ledger.missing_fees() == 0 && state.health.is_none()
            && state.halted.is_empty() && state.authority_faults.is_empty()
            && state.unsettled_terminal_reports().next().is_none()
            && state.ledger.lookup_trade(self.trade).is_ok_and(|row| row.is_some_and(|t|
                t.execution_ms == Some(self.transaction_ms) && t.fee.is_some()
                && t.managed_order_id.is_some() && t.managed_order_generation.is_some()
                && t.maker == Some(true) && t.forced_close_reason.is_none()))
    }
}

#[derive(Clone)]
pub struct Session {
    binding: Binding,
    adapter_fingerprint: String,
    last_private_transport_ns: u64,
    last_public_transport_ns: u64,
    last_depth_transport_ns: u64,
    last_public_connection: Option<u32>,
    /// The public transport epoch the journal held when this session began.
    public_epoch: u64,
    private_epoch: u64,
    last_private_connection: Option<u32>,
    market: MarketAdapter,
    /// An order-caused ACCOUNT_UPDATE that arrived before its fill was
    /// fully booked, corroborated once it is.
    deferred_account: Option<(u64,Option<u64>,private::AccountUpdate)>,
    own_execution: Option<BookingCut>,
    paired_delta: Option<(u64, BookingCut, private::AccountUpdate)>,
    retained: RefCell<Option<mm_core::engine::FundedPortfolio>>,
    /// The lifecycle's protection policy for the installed model.
    model: Option<ModelConfig>,
    /// Set only by the dedicated daemon entry point, never by service JSON.
    /// The daemon reviews working orders inside a batch and all due
    /// economics at its boundary, including an interrupted drain.
    defer_economic_review: bool,
    pending_review_source: Option<ReviewSource>,
    command_receive_ns: RefCell<std::collections::BTreeMap<u64, u64>>,
    service_clock: Option<DecisionClock>,
    /// Decision notes drained by the daemon into the run log.
    decision_notes: RefCell<Vec<DecisionNote>>,
    /// When the review now waiting for its search was first seen due.
    decision_due_ns: std::cell::Cell<Option<u64>>,
    next_review_ns: std::cell::Cell<Option<u64>>,
    economic_blocker: RefCell<Option<String>>,
    decision_worker: DecisionWorkerSlot,
    /// Decisions evaluated, those that chose a candidate, those that ended
    /// Unknown, and evaluations refused before a record was committed.
    decisions: std::cell::Cell<u64>,
    decisions_chosen: std::cell::Cell<u64>,
    decisions_unknown: std::cell::Cell<u64>,
    decision_refusals: std::cell::Cell<u64>,
    blocked_reviews: std::cell::Cell<u64>,
    /// The previous run stopped cleanly: a complete reconciliation also
    /// clears the `shutdown_requested` halt it left. Set at startup only,
    /// and dropped when this run's own shutdown begins.
    clear_shutdown_on_reconcile: bool,
    /// Whether a complete reconciliation also clears the server clock halt
    /// (`clock_check::SERVER_CLOCK_HALT`). Off by default; the driver turns
    /// it on only in a run that measured the clock in bounds at its start
    /// and has not latched the halt itself.
    clear_clock_halt_on_reconcile: bool,
    /// The driver saw the independent watchdog ready on this turn: a
    /// complete reconciliation may then release `watchdog_unavailable`.
    clear_watchdog_halt_on_reconcile: bool,
    /// Immediate pings on the private stream worker (`stream::PingNow`);
    /// set by the daemon that runs the worker.
    private_ping: Option<crate::stream::PingNow>,
    /// Ends the service thread's idle park when the decision worker has a
    /// result; set by the daemon that runs the loop.
    waker: Option<crate::wake::Waker>,
}
/// One decision the session took or refused, for the run log.
#[derive(Clone, Debug, Serialize)]
pub struct DecisionNote {
    /// None for blockers that did not run a search.
    pub evaluated_hawkes: Option<crate::model_lifecycle::HawkesRevision>,
    pub sequence: u64,
    pub wal_sequence: u64,
    pub now_ns: u64,
    pub trigger: Option<String>,
    pub elapsed_ns: u64,
    pub record: Option<std::sync::Arc<DecisionRecord>>,
    pub refusal: Option<String>,
    /// The refusal is a finished search whose cut no longer binds: the
    /// current cut is still to be valued.
    pub superseded: bool,
    /// The committed cut the evaluation read (its submission to the search).
    pub cut_ns: u64,
    /// Monotonic time from submitting that cut to the encoded proposal being
    /// ready. This includes worker scheduling and record encoding.
    pub cut_to_proposal_ns: Option<u64>,
    /// Same submission clock, stopping before journal encoding.
    pub cut_to_diff_ns: Option<u64>,
    /// Receive time of the latest real ingress frame associated with this cut.
    pub ingress_receive_ns: Option<u64>,
    pub applied_at_ns: Option<u64>,
    /// When this review was first seen due on the event thread: the wait for
    /// a busy search and for the result to be taken are inside `now_ns − due_ns`.
    pub due_ns: u64,
    /// A dependency blocker noted without a search (no model, no control
    /// snapshot, authority facts): the state itself shows the cause.
    pub blocked: bool,
}

#[derive(Clone)]
struct ReviewSource {
    name: String,
    ingress_receive_ns: Option<u64>,
}

#[derive(Clone, Copy)]
struct DecisionClock {
    origin: std::time::Instant,
    base_ns: u64,
}

impl DecisionClock {
    fn now_ns(self) -> Option<u64> {
        self.base_ns.checked_add(u64::try_from(self.origin.elapsed().as_nanos()).ok()?)
    }

    fn instant_at_ns(self, timestamp_ns: u64) -> Option<std::time::Instant> {
        let elapsed_ns = timestamp_ns.checked_sub(self.base_ns)?;
        self.origin.checked_add(std::time::Duration::from_nanos(elapsed_ns))
    }
}

pub(crate) struct LearningReceipt<'a> {
    pub applied_state: &'a mm_core::engine::State,
    pub frame: &'a Frame,
    pub training_exclusion: Option<String>,
    pub apply_ns: u64,
    pub causal_gap: Option<String>,
    pub record_sequence: u64,
}
/// A duplicate cash row can carry native attribution without changing book cash.
fn classify_frame(before: &mm_core::engine::State, frame: &Frame) -> Result<(bool, bool)> {
    if frame.source == "private/history" && !frame.facts.is_empty() {
        let mut repeated = true;
        for fact in &frame.facts {
            if let mm_core::input::Fact::Cash { id, delta, residual, capital, .. } = fact
                && before.ledger.lookup_cash(id)? == Some((*delta, *residual, *capital))
            {
                continue;
            }
            repeated = false;
            break;
        }
        if repeated { return Ok((false, true)); }
    }
    let metadata_only = before.public_reconstruction(frame)?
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
    Ok((unsupported_query(before, frame), metadata_only))
}
fn training_exclusion(
    unsupported_query: bool,
    metadata_only: bool,
    frame: &Frame,
) -> Option<String> {
    if unsupported_query {
        Some("historical query lacks a joint observation contract".into())
    } else if frame.facts.iter().any(|fact| matches!(fact, mm_core::input::Fact::ForcedFill { .. })) {
        Some("exchange-initiated execution lacks an ordinary order likelihood".into())
    } else if frame.is_funding_cash_batch() {
        Some("settled funding is ledger evidence without a qualified receipt likelihood".into())
    } else if metadata_only {
        Some("metadata or historical reconstruction is not a new model sample".into())
    } else {
        None
    }
}
/// Whether a record changed a public input the public window reads: the
/// book, the Official Mark and reference, the public source cursors or the
/// configuration (contract units and support).
fn public_inputs_changed(before: &mm_core::engine::State, after: &mm_core::engine::State) -> bool {
    let book = |state: &mm_core::engine::State| {
        (state.book.epoch, state.book.sequence, state.book.receive_ns, state.book.invalid.clone())
    };
    let mark = |mark: &Option<mm_core::facts::OfficialMark>| serde_json::to_vec(mark).ok();
    !std::sync::Arc::ptr_eq(&before.config, &after.config)
        || book(before) != book(after)
        || before.public_sources != after.public_sources
        || mark(&before.official_mark) != mark(&after.official_mark)
        || mark(&before.reference_price) != mark(&after.reference_price)
}
fn causal_gap(after: &mm_core::engine::State) -> Option<String> {
    after
        .public_sources
        .iter()
        .find(|(_, cursor)| cursor.identified_gap())
        .map(|(source, cursor)| format!("{source}: {:?}", cursor.gap))
}
impl<'a> LearningReceipt<'a> {
    /// A frame the public Learner reads. Not the own-order streams nor the
    /// transport heartbeats, and not a frame of authority metadata alone:
    /// the light account refresh commits a frame with no fact at all
    /// (`auto_recovery`, every few seconds within the account health TTL)
    /// and the exchangeInfo refresh one with only its `AuthorityObservation`.
    /// Neither observes the public market nor interrupts its streams, which
    /// keep their own gap identities (`PublicCursor`); read as a
    /// "metadata" exclusion, each ended the public conditioning run and
    /// discarded the open trade nodes (Tokyo 12-13: Official-Mark
    /// uncovered Mark updates 252 of 562 at 1 s marks).
    pub(crate) fn observes_history_frame(frame: &Frame) -> bool {
        use mm_core::input::Fact;
        if frame.source.starts_with("private/")
            || matches!(frame.source.as_str(), "public/transport" | "public/transport/depth")
        {
            return false;
        }
        // Recovery can commit historical Funding, account and matching
        // receipts long after capture. Those update Core and private
        // statistics, never the public receive clock. A mixed frame with
        // any market fact still passes through every continuity gate.
        frame.source.starts_with("public/") || frame.facts.iter().any(|fact| matches!(fact,
            Fact::PublicObservation(_) | Fact::OfficialMark(_) | Fact::ReferencePrice(_)
            | Fact::PublicTrade(_) | Fact::HistoricalPublicTrade(_) | Fact::Ticker(_)
            | Fact::BookSnapshot(_) | Fact::BookDelta(_) | Fact::BookInvalid(_)))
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
        // A frame the Trader itself commits (recovery, history queries)
        // carries the service clock at commit, not a public receipt time:
        // public frames received before it may still be queued. When it
        // leaves every public input the window reads unchanged (book, Mark,
        // reference, public cursors, contract), it is no public observation,
        // as private frames are not; own-order changes reach the window the
        // same way theirs do, through the own-display gate of the next public
        // receipt. Read as one, its later stamp ended the run as a receive
        // clock regression at the next queued public frame.
        if !frame.source.starts_with("public/") && !public_inputs_changed(before, after) {
            return Ok(None);
        }
        let (unsupported, metadata) = classify_frame(before, frame)?;
        Ok(Some(Self {
            applied_state: after,
            frame,
            training_exclusion: training_exclusion(
                unsupported,
                metadata,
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
        // The daemon binds the engine before opening its streams.
        binding.check_state(engine.state())?;
        let adapter_fingerprint = engine.state().adapter_binding.clone()
            .ok_or("session requires a bound engine")?;
        crate::model_lifecycle::resource_pressure::start_observer();
        let identity = binding.contract.identity.clone();
        let market = MarketAdapter::new(binding.venue, identity.clone(), engine.state())?;
        Ok(Self {
            binding,
            adapter_fingerprint,
            last_private_transport_ns: 0,
            last_public_transport_ns: 0,
            last_depth_transport_ns: 0,
            last_public_connection: None,
            public_epoch: engine
                .state()
                .source_epochs
                .iter()
                .filter(|(source, _)| {
                    matches!(source.as_str(), "public/transport" | "public/transport/depth")
                })
                .map(|(_, epoch)| *epoch)
                .max()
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
            deferred_account: None,
            own_execution: None,
            paired_delta: None,
            retained: RefCell::new(None),
            model: None,
            defer_economic_review: false,
            pending_review_source: None,
            command_receive_ns: RefCell::default(),
            service_clock: None,
            decision_notes: RefCell::new(Vec::new()),
            decision_due_ns: std::cell::Cell::new(None),
            next_review_ns: std::cell::Cell::new(None),
            economic_blocker: RefCell::new(None),
            decision_worker: DecisionWorkerSlot::default(),
            decisions: std::cell::Cell::new(0),
            decisions_chosen: std::cell::Cell::new(0),
            decisions_unknown: std::cell::Cell::new(0),
            decision_refusals: std::cell::Cell::new(0),
            blocked_reviews: std::cell::Cell::new(0),
            clear_shutdown_on_reconcile: false,
            clear_clock_halt_on_reconcile: false,
            clear_watchdog_halt_on_reconcile: false,
            private_ping: None,
            waker: None,
        })
    }
    pub(crate) fn binding(&self) -> &Binding {
        &self.binding
    }
    // Neither the session binding nor its namespace can change in place.
    // Still reject a different engine before consuming any of its facts.
    fn check_engine(&self, engine: &Engine) -> Result<()> {
        let state = engine.state();
        if state.adapter_binding.as_ref() != Some(&self.adapter_fingerprint)
            || state.config.contract != self.binding.contract
        {
            return Err("session/engine binding mismatch".into());
        }
        Ok(())
    }
    pub(crate) fn bind_private_ping(&mut self, ping: crate::stream::PingNow) {
        self.private_ping = Some(ping);
    }
    /// Asks the private stream worker to ping now: the next private
    /// transport frame is then its pong, one round trip away.
    pub(crate) fn request_private_ping(&self) {
        if let Some(ping) = &self.private_ping {
            ping.request();
        }
    }
    pub(crate) fn bind_waker(&mut self, waker: crate::wake::Waker) {
        self.waker = Some(waker);
    }
    pub(crate) fn bind_service_clock(&mut self, origin: std::time::Instant, base_ns: u64) {
        self.service_clock = Some(DecisionClock { origin, base_ns });
    }
    pub(crate) fn defer_economic_review(&mut self) {
        self.defer_economic_review = true;
    }
    pub(crate) fn has_prepared_note(&self) -> bool {
        self.decision_notes.borrow().iter().any(|n| n.record.as_ref()
            .is_some_and(|r| !r.plan.commands.is_empty()))
    }
    pub(crate) fn take_decision_notes(&mut self) -> impl Iterator<Item = DecisionNote> + '_ {
        self.decision_notes.get_mut().drain(..)
    }
    pub(crate) fn take_command_receive_ns(&self, command_id: u64) -> Option<u64> {
        self.command_receive_ns.borrow_mut().remove(&command_id)
    }
    /// Since when a due review has been waiting for its record, if one is.
    pub(crate) fn decision_due_since(&self) -> Option<u64> {
        self.decision_due_ns.get()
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

    pub fn blocked_reviews(&self) -> u64 { self.blocked_reviews.get() }

    /// Public redeliveries dropped per stream (`MarketAdapter::redeliveries`).
    pub fn public_redeliveries(&self) -> std::collections::BTreeMap<mm_core::input::PublicStream, crate::market::Redeliveries> {
        self.market.redeliveries().clone()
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
    pub(crate) fn account_update_pending(&self) -> bool {
        self.deferred_account.is_some()
    }
    // No send or account renewal can use this narrowly scoped proof.
    // Invalidate permanently on the first changed dependency.
    fn resting_risk(&self, state: &mm_core::engine::State, now: u64) -> Result<()> {
        let mut retained = self.retained.borrow_mut();
        if !self.account_update_pending()
            && retained.as_ref().is_some_and(|p| state.retains_funded_remainder(p, now))
        { return Ok(()); }
        *retained = None;
        state.check_risk(now)
    }
    pub(crate) fn paired_delta(&self, state: &mm_core::engine::State, sequence: u64)
        -> Option<&private::AccountUpdate> {
        self.paired_delta.as_ref().filter(|(n,cut,_)| *n == sequence && cut.current(state))
            .map(|(_,_,a)| a)
            .filter(|packet| {
                let (Some([balance]),Some([position])) =
                    (packet.balances.as_deref(),packet.positions.as_deref()) else { return false };
                [balance.wallet.as_deref(),position.isolated_wallet.as_deref()]
                    .into_iter().all(|amount| amount.is_some_and(|amount|
                        mm_core::rounded_atoms(amount,self.binding.contract.money_decimals)
                            .is_ok_and(|(_,residual)| residual == 0)))
            })
    }
    pub(crate) fn account_reconciled(&mut self) {
        self.own_execution = None;
        self.paired_delta = None;
        *self.retained.get_mut() = None;
        self.deferred_account = None;
    }
    /// Derive health only from committed facts and proven transport state.
    /// This method never manufactures account reconciliation or posterior state.
    pub fn refresh_health(&self, engine: &mut Engine, now_ns: u64) -> Result<()> {
        self.check_engine(engine)?;
        use mm_core::health::{FeedHealth, SystemHealth};
        let state = engine.state();
        let ttl = state
            .config
            .safety_policy
            .health_ttl_ms
            .checked_mul(1_000_000)
            .ok_or("health ttl overflow")?;
        let (book, trade, reference) =
            mm_core::health::public(state, self.last_depth_transport_ns, ttl, now_ns)?;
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
        let account = if self.account_update_pending() {
            FeedHealth::invalid("unmatched private order balance update")
        } else {
            mm_core::health::account(state, ttl, now_ns)?
        };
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
        self.observe_model(engine, trigger.as_ref(), now_ns, Review::Evaluate)?;
        self.refresh_health(engine, now_ns)
    }

    /// Immutable expiry of the one outstanding valuation. A newer market
    /// observation must not keep moving the publication boundary forward.
    pub(crate) fn applicable_job(&self, now: u64) -> Option<u64> {
        self.decision_due_ns.get()?;
        let slot = self.decision_worker.0.borrow();
        let worker = slot.as_ref()?;
        worker.submitted_ns.filter(|_| now < worker.applicable_until_ns)
    }

    /// One nonblocking opportunity for the outgoing model. Never wait for
    /// the worker or enqueue another job against a basis about to change.
    pub(crate) fn drain_before_publication(&mut self, engine: &mut Engine, now_ns: u64) -> Result<()> {
        if !self.decision_worker.0.borrow().as_ref()
            .and_then(|w| w.submitted_ns).is_some_and(|cut| cut <= now_ns) {
            return Ok(());
        }
        self.refresh_health(engine, now_ns)?;
        self.observe_model(engine, self.pending_review_source.as_ref(), now_ns, Review::Drain)?;
        self.refresh_health(engine, now_ns)
    }

    pub(crate) fn review_after_pairing(event: &str) -> bool {
        matches!(event, "TRADE_LITE" | "ACCOUNT_UPDATE" | "ORDER_TRADE_UPDATE")
    }

    pub(crate) fn protect_private_cut(&self, engine: &mut Engine) -> Result<()> {
        let now = engine.state().clock_ns;
        self.observe_model(engine, None, now, Review::Protect)
    }

    /// Run after the ingress handler has paired private balance evidence.
    /// Use the single existing worker. While it is busy, the latest state
    /// supersedes intermediate cuts without adding jobs to its inbox.
    pub(crate) fn review_working_orders(&mut self, engine: &mut Engine) -> Result<bool> {
        let Some(source) = self.pending_review_source.as_ref() else { return Ok(false) };
        let private = source.name.starts_with("private/");
        let market = source.name.starts_with("public/");
        if !private && !market { return Ok(false); }
        // Every frame already ran protection in observe_model(Protect).
        // Keep crossed-order cancellation synchronous. Submit public valuation
        // once after this bounded drain's lifecycle publication, so installing
        // the pending model cannot immediately obsolete a just-submitted cut.
        if !private && (engine.state().active_orders().len() == 0
            || !matches!(source.name.as_str(), "public/bookTicker" | "public/depth")) {
            return Ok(false);
        }
        let at = engine.state().clock_ns;
        let ttl = match self.model.as_ref() {
            Some(config) => Self::cancel_ttl_ns(engine, config)?,
            None => engine.state().config.safety_policy.health_ttl_ms.checked_mul(1_000_000)
                .ok_or("health ttl overflow")?,
        };
        engine.prepare_crossed_cancels(ttl, at)?;
        if private { self.tick_model(engine, at)?; }
        Ok(engine.state().pending_commands().any(|(_, intent)| {
            intent.status == mm_core::engine::CommandStatus::Prepared
                && matches!(intent.command.action, mm_core::joint::control::Action::Cancel { .. })
        }))
    }



    fn record_statistical_unknown(&self, engine: &Engine, trigger: Option<&str>, now_ns: u64, reason: &str) {
        self.record_unknown_with_prefix(engine, trigger, now_ns, "", reason);
    }

    fn record_unknown_with_prefix(&self, engine: &Engine, trigger: Option<&str>, now_ns: u64, prefix: &str, reason: &str) {
        self.blocked_reviews.set(self.blocked_reviews.get().saturating_add(1));
        // Count every blocked review, but emit a note only on a dependency
        // transition. Diagnostics and independent protection still run.
        let mut blocker = self.economic_blocker.borrow_mut();
        if blocker.as_deref().and_then(|message| message.strip_prefix(prefix)) == Some(reason) {
            return;
        }
        let message = format!("{prefix}{reason}");
        // The transition is already emitted through the bounded run log.
        *blocker = Some(message.clone());
        self.decision_notes.borrow_mut().push(DecisionNote {
            evaluated_hawkes: None,
            sequence: engine.state().sequence,
            wal_sequence: engine.wal_sequence(),
            now_ns,
            trigger: trigger.map(str::to_owned),
            elapsed_ns: 0,
            record: None,
            refusal: Some(message),
            superseded: false,
            cut_ns: now_ns,
            cut_to_proposal_ns: None,
            cut_to_diff_ns: None,
            ingress_receive_ns: None,
            applied_at_ns: None,
            due_ns: now_ns,
            blocked: true,
        });
    }

    /// Both the initial and refill paths must keep an earlier scheduler
    /// wake and report a scheduling failure through the same channel.
    fn review_due(&self, engine: &Engine, trigger: Option<&str>, now_ns: u64) -> Result<bool> {
        self.next_review_ns.set(None);
        match engine.next_work(now_ns, engine.state().next_command_id()?) {
            Ok(Work::Decide { .. }) => return Ok(true),
            Ok(Work::WaitUntil { at_ns }) if at_ns > now_ns => self.next_review_ns.set(Some(at_ns)),
            Ok(_) => {}
            Err(reason) => self.record_unknown_with_prefix(engine, trigger, now_ns, "Unknown: scheduler: ", &reason),
        }
        Ok(false)
    }

    pub(crate) fn next_review_ns(&self) -> Option<u64> {
        let expiry = self.retained.borrow().as_ref().map(|p| p.expires_ns());
        self.next_review_ns.get().into_iter().chain(expiry).min()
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
    fn apply_frame(
        &mut self,
        engine: &mut Engine,
        frame: impl Into<std::sync::Arc<Frame>>,
        apply_ns: u64,
        public_transport: bool,
        live_ingress: bool,
    ) -> Result<u64> {
        let frame = frame.into();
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
        // Such a batch is no model sample (`training_exclusion`) and is
        // applied without an economic review. It does not suspend the market
        // model: the market memory is driven by public trades alone, and an
        // empty or unsupported account page carries none (Tokyo 2026-12-13:
        // every routine empty history page re-formed the memory from rest,
        // 145 times in 4 minutes, and the model was rebuilt each time).
        let (unsupported_query, metadata_only) = classify_frame(engine.state(), &frame)?;
        let source = ReviewSource {
            name: frame.source.clone(),
            ingress_receive_ns: live_ingress.then_some(frame.receive_ns),
        };
        let frame_is_corroboration = frame.source == "private/ACCOUNT_UPDATE"
            && !self.account_update_pending() && frame.facts.is_empty() && engine.state().halted.is_empty();
        let had_prefix = self.retained.get_mut().is_some();
        let retained = if private_frame && !self.account_update_pending() {
            engine.state().funded_remainder(&frame, apply_ns)
        } else { None };
        let sequence = engine.apply(Event::EvidenceApplied {
            frame,
            applied_ns: apply_ns,
            public_transport,
        })?;
        crate::stage_marks::stamp(crate::stage_marks::Mark::Book);
        if private_frame {
            if retained.is_some() || !frame_is_corroboration {
                *self.retained.get_mut() = retained;
            }
            crate::stage_marks::stamp(crate::stage_marks::Mark::Private);
        }
        self.refresh_health(engine, apply_ns)?;
        if metadata_only || unsupported_query {
            if had_prefix {
                self.observe_model(engine, None, apply_ns, Review::Protect)?;
            }
            return Ok(sequence);
        }
        self.review_frame(engine, source, apply_ns)?;
        Ok(sequence)
    }
    /// The review a committed frame, or the last quote of a run, asks for.
    fn review_frame(&mut self, engine: &mut Engine, source: ReviewSource, apply_ns: u64) -> Result<()> {
        let reviewed_cut = engine.state().sequence;
        if self.defer_economic_review {
            // The live ingress driver closes this review immediately or
            // after the adjacent fee report, before any dispatch.
            let private_review = source.name.strip_prefix("private/").is_some_and(Self::review_after_pairing);
            self.pending_review_source = Some(source);
            if !private_review { self.observe_model(engine, None, apply_ns, Review::Protect)?; }
        } else {
            self.observe_model(engine, Some(&source), apply_ns, Review::Evaluate)?;
        }
        // Review can append decisions or protection records. Only a changed
        // cut can change health here (transport and evaluation time are fixed).
        if engine.state().sequence != reviewed_cut {
            self.refresh_health(engine, apply_ns)?;
        }
        Ok(())
    }
    /// The official rules and limits of one exchangeInfo reply become the
    /// canonical authority observation. `rules` and `evidence_hash` (the
    /// reply body's) were derived from the reply by the worker that read it;
    /// here they are compared with the kernel's order bound and the clock,
    /// and committed. Recovery checks the request expiry before admission.
    pub(crate) fn official_rules_at(
        &mut self,
        engine: &mut Engine,
        rules: &crate::instrument::OfficialRules,
        evidence_hash: String,
        receive_ns: u64,
        valid_until_ns: u64,
    ) -> Result<()> {
        let endpoint = "/fapi/v1/exchangeInfo";
        let validated = (|| {
            let max_open_orders = rules.max_num_orders.clone()?
                .ok_or("exchangeInfo lacks MAX_NUM_ORDERS")?;
            Ok((rules.limits.clone()?, max_open_orders))
        })();
        let (rate_limits, max_open_orders) = match validated {
            Ok(limits) => limits,
            Err(reason) => {
                engine.apply(Event::Trip {
                    reason: "exchange_rules_changed".into(),
                })?;
                return Err(reason);
            }
        };
        let source = format!("official{endpoint}");
        let sequence = engine
            .state()
            .source_sequences
            .get(&source)
            .map_or(Ok(1), |(s, _)| {
                s.checked_add(1).ok_or("official source sequence overflow")
            })?;
        let observation = mm_core::input::AuthorityObservation {
            endpoint: endpoint.into(),
            evidence_hash: evidence_hash.clone(),
            contract_sha256: mm_core::joint::controller::fingerprint(&self.binding.contract)?,
            receive_ns,
            request_started_ns: None,
            wall_time_ns: None,
            valid_until_ns: Some(valid_until_ns),
            clock_offset_ms: None,
            server_time_ms: None,
            accounting_time_policy: None,
            rate_limits,
            max_open_orders: Some(max_open_orders),
        };
        self.check_engine(engine)?;
        self.apply_frame(
            engine,
            Frame {
                epoch: 1,
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source,
                sequence,
                receive_ns,
                wall_time_ns: 0,
                exchange_time_ns: None,
                evidence_hash,
                facts: vec![mm_core::input::Fact::AuthorityObservation(observation)],
            },
            receive_ns.max(engine.state().clock_ns),
            false,
            false,
        )?;
        Ok(())
    }
    /// One public frame as the stream worker decoded it (`stream::Body`):
    /// duplicates, the connection epoch and the book's sequence are checked
    /// here and the frame committed once. The frame's bytes are not read
    /// again.
    fn public_decoded_at(
        &mut self,
        engine: &mut Engine,
        arrival: PublicArrival,
        apply_ns: u64,
    ) -> Result<()> {
        let PublicArrival { frame, receive_ns, connection, wall_time_ns, sampled_receive_ns } = arrival;
        if sampled_receive_ns.is_some_and(|sampled| sampled > receive_ns) {
            return Err("sampled public receive time exceeds the ordered receipt time".into());
        }
        self.check_engine(engine)?;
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
        let PublicFrame {
            evidence_sha256,
            event,
        } = frame;
        let event = match event {
            Ok(event) => {
                let observation = self.market.observation(
                    &event,
                    evidence_sha256,
                    connection,
                    sampled_receive_ns,
                    connection.map(|_| self.binding.environment.as_str().into()),
                );
                Ok((event, observation))
            }
            Err(reject) => Err((reject, evidence_sha256)),
        };
        let mut late_trade = false;
        if let Ok((_, observation)) = &event {
            let cursor = engine
                .state()
                .public_sources
                .get(observation.stream.source());
            match cursor.map_or(Ok(false), |cursor| -> Result<bool> {
                Ok(cursor.duplicate(observation)? && !cursor.reconstructs_depth(observation))
            }) {
                Ok(true) => {
                    if let Some(cursor) = cursor {
                        self.market.count_redelivery(observation, cursor);
                    }
                    return Ok(());
                }
                Err(reason) => {
                    engine.apply(Event::ModelFault {
                        reason: reason.clone(),
                    })?;
                    return Err(reason);
                }
                Ok(false) => {}
            }
            late_trade = observation.stream == mm_core::input::PublicStream::AggregateTrade
                && cursor
                    .and_then(|cursor| cursor.native_sequence)
                    .zip(observation.native_sequence)
                    .is_some_and(|(high, id)| id < high);
        }
        if late_trade
            && let Ok((
                PublicEvent {
                    content: Content::Trade(trade),
                    ..
                },
                mut observation,
            )) = event
        {
            // Late missing public evidence is not applied to today's BBO,
            // trade or past policy. Preserve the complete observed trade so a
            // verified conditional reconstruction has price/quantity/side,
            // not only an identity hash.
            let historical_trade = mm_core::input::Fact::HistoricalPublicTrade(trade);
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
            let frame = Frame {
                epoch: observation.epoch,
                run_id: self.binding.deployment.clone(),
                identity: self.binding.contract.identity.clone(),
                source,
                sequence,
                receive_ns,
                wall_time_ns: wall_time_ns.unwrap_or(0),
                exchange_time_ns,
                evidence_hash: observation.payload_sha256.clone(),
                facts: vec![
                    mm_core::input::Fact::PublicObservation(observation),
                    historical_trade,
                ],
            };
            let result = self.apply_frame(engine, frame, apply_ns, false, true);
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
            return result.map(|_| ());
        }
        // Any frame on the public connection proves it alive at `receive_ns`;
        // health derived while committing this frame must already see that.
        let previous = std::mem::replace(&mut self.last_public_transport_ns, receive_ns);
        let previous_depth = self.last_depth_transport_ns;
        if event.as_ref().is_ok_and(|(_, observation)|
            mm_core::health::renews_depth(observation.stream.source())) {
            self.last_depth_transport_ns = receive_ns;
        }
        // The snapshot bridge state the frame leads to, adopted once the
        // core has accepted the frame (or there is nothing to commit).
        let mut awaiting_bridge = None;
        let mut facts_committed = false;
        let committed = (|| {
            let (frame, awaiting) = self.market.canonical_frame(
                engine.state(),
                event,
                receive_ns,
            )?;
            awaiting_bridge = Some(awaiting);
            let Some(mut frame) = frame else {
                self.refresh_health(engine, apply_ns)?;
                return Ok(());
            };
            frame.wall_time_ns = wall_time_ns.unwrap_or(0);
            // Canonical facts, including BookInvalid, must reach the durable
            // core even when the statistical observation is unsupported. A
            // frame without Delivered remains a canonical-only frame.
            let (source, sequence, hash) = (
                frame.source.clone(),
                frame.sequence,
                frame.evidence_hash.clone(),
            );
            let result = self.apply_frame(engine, frame, apply_ns, true, true);
            facts_committed = engine
                .state()
                .source_sequences
                .get(&source)
                .is_some_and(|(seq, h)| *seq == sequence && *h == hash);
            result.map(|_| ())
        })();
        if let Some(awaiting) = awaiting_bridge
            && (committed.is_ok() || facts_committed)
        {
            self.market.set_awaiting_bridge(awaiting);
        }
        match committed {
            Ok(()) => Ok(()),
            Err(reason) => {
                if !facts_committed {
                    self.last_public_transport_ns = previous;
                    self.last_depth_transport_ns = previous_depth;
                }
                Err(Self::refuse_public(engine, reason)?)
            }
        }
    }
    /// A rejected source event cannot leave a previously usable model
    /// quoting through an unidentified gap or conflict.
    fn refuse_public(engine: &mut Engine, reason: String) -> Result<String> {
        engine.apply(Event::ModelFault { reason: format!("public evidence rejected: {reason}") })?;
        Ok(reason)
    }
    /// One user data frame as the stream worker decoded it (`stream::Body`);
    /// `Err` when the worker found it not to be valid evidence. The frame's
    /// bytes are not read again.
    pub(crate) fn private_decoded_at(
        &mut self,
        engine: &mut Engine,
        evidence: Result<private::PrivateEvidence>,
        receive_ns: u64,
        apply_ns: u64,
        wall_time_ns: Option<u64>,
        connection: Option<u32>,
    ) -> Result<u64> {
        self.check_engine(engine)?;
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
        let result = self.private_inner(engine, evidence, receive_ns, apply_ns, wall_time_ns);
        if result.is_err() {
            engine.apply(Event::Trip {
                reason: "private_evidence_invalid".into(),
            })?;
        }
        result
    }
    pub fn disconnect(&mut self, engine: &mut Engine, private: bool) -> Result<()> {
        self.check_engine(engine)?;
        if private {
            self.own_execution = None;
            self.paired_delta = None;
            *self.retained.get_mut() = None;
            self.deferred_account = None;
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
        self.check_engine(engine)?;
        engine.apply(Event::BookInvalid {
            reason: reason.into(),
        })?;
        self.last_public_transport_ns = 0;
        self.last_depth_transport_ns = 0;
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
        depth: bool,
        now_ns: u64,
        apply_ns: u64,
    ) -> Result<u64> {
        self.check_engine(engine)?;
        let source = if private {
            "private/transport"
        } else if depth {
            "public/transport/depth"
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
            frame: std::sync::Arc::new(Frame {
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
            if depth {
                self.last_depth_transport_ns = now_ns;
            }
        }
        Ok(sequence)
    }
    /// Return whether every execution became a managed or forced fact.
    /// Equal net positions alone cannot prove that none were omitted.
    pub(crate) fn apply_history(
        &mut self,
        engine: &mut Engine,
        fills: &[private::Fill],
        evidence_hash: &str,
        extra: Vec<mm_core::input::Fact>,
        now_ns: u64,
    ) -> Result<bool> {
        self.check_engine(engine)?;
        let private::FillBatch {
            mut facts,
            external,
            ..
        } = private::stage_fills(&self.binding, engine.state(), fills)?;
        let complete = facts.len() == fills.len();
        let carried_facts = !extra.is_empty();
        let prior_len = facts.len();
        for fact in extra {
            if let mm_core::input::Fact::Cash { id, delta, residual, capital, .. } = &fact
                && engine.state().ledger.lookup_cash(id)? == Some((*delta, *residual, *capital))
            {
                continue;
            }
            facts.push(fact);
        }
        if carried_facts && facts.len() == prior_len && fills.is_empty() {
            return Ok(complete);
        }
        let source = "private/history";
        let sequence = engine
            .state()
            .source_sequences
            .get(source)
            .map_or(Ok(1), |s| {
                s.0.checked_add(1).ok_or("history sequence overflow")
            })?;
        self.apply_frame(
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
            false,
        )?;
        // As on the stream: the reconciliation that follows decides whether
        // the account still agrees with the ledger.
        if external > 0 {
            engine.apply(Event::Trip {
                reason: "account_refresh_required".into(),
            })?;
        }
        Ok(complete)
    }
    /// See `clear_shutdown_on_reconcile`.
    pub fn set_clear_shutdown_on_reconcile(&mut self, clear: bool) {
        self.clear_shutdown_on_reconcile = clear;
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
    pub(crate) fn reconcile_clears(&self) -> impl Iterator<Item = &'static str> {
        // Account restrictions can persist after a successful reconcile and
        // are released through the explicit operator halt-clear path.
        [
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
        ].into_iter()
            .chain(self.clear_shutdown_on_reconcile.then_some(mm_core::engine::SHUTDOWN_HALT))
            .chain(self.clear_clock_halt_on_reconcile.then_some(crate::clock_check::SERVER_CLOCK_HALT))
            .chain(self.clear_watchdog_halt_on_reconcile.then_some("watchdog_unavailable"))
    }
    pub fn recover(
        &mut self,
        engine: &mut Engine,
        coverage: crate::reconcile::Coverage,
        orders: &[crate::private::Order],
    ) -> Result<mm_core::recovery::Report> {
        let snapshot = crate::reconcile::snapshot(&self.binding, engine.state(), coverage, orders)?;
        let resume = self.clear_shutdown_on_reconcile
            && engine.state().halted.contains(mm_core::engine::SHUTDOWN_HALT);
        engine.apply(if resume {
            Event::ResumeReconciliation(Box::new(snapshot))
        } else {
            Event::Reconciliation(Box::new(snapshot))
        })?;
        let report = engine
            .state()
            .recovery
            .clone()
            .ok_or("recovery report missing")?;
        if report.issues.is_empty() {
            // Retain the halt and retry full recovery if a clean snapshot
            // could not establish the next operating boundary.
            if resume && (engine.state().operating_opening.is_none()
                || engine.state().operating_ledger.closing.is_some())
            {
                return Ok(report);
            }
            self.account_reconciled();
            for reason in self.reconcile_clears() {
                // The snapshot itself may have advanced canonical time or
                // invalidated the proof since the driver granted permission.
                if reason == crate::clock_check::SERVER_CLOCK_HALT {
                    let state = engine.state();
                    let endpoint = "/fapi/v1/time";
                    if state.authority_faults.contains_key(endpoint)
                        || state.authority_sources.get(endpoint)
                            .and_then(|proof| proof.request_accounting_range(state.clock_ns)).is_none()
                    {
                        continue;
                    }
                }
                if engine.state().halted.contains(reason) {
                    engine.apply(Event::ClearTrip {
                        reason: reason.into(),
                        reconciliation_hash: report.snapshot_hash.clone(),
                    })?;
                }
            }
            self.clear_shutdown_on_reconcile = false;
        }
        Ok(report)
    }
}

/// NEW or AMENDMENT can arrive after a status query, even after another
/// generation has entered. Supplement only the entry clock in that case.
/// Never copy the current order's cumulative quantity into an older receipt.
fn stage_private_entry(
    batch: &mut private::FillBatch,
    intent: &mm_core::engine::Intent,
    observed: &private::Order,
    effective_ms: u64,
    receive_ns: u64,
    evidence: &str,
) -> Result<()> {
    if intent.attempted_ns.is_none_or(|attempt| receive_ns < attempt)
        || effective_ms == 0 || !(0..=observed.total).contains(&observed.filled)
    {
        return Err("invalid private entry time or cumulative quantity".into());
    }
    let mut entry = Receipt {
        command_id: intent.command.id,
        outcome: ReceiptOutcome::Accepted,
        rejection_rule: None,
        total: observed.total,
        filled: observed.filled,
        terminal: observed.terminal,
        effective_ms: Some(effective_ms),
        placed_ms: None,
        evidence: evidence.to_owned(),
    };
    if let Some(prior) = &intent.receipt {
        if prior.outcome != ReceiptOutcome::Accepted
            || prior.total != observed.total
            || prior.effective_ms.is_some_and(|time| time != effective_ms)
            || prior.terminal && observed.filled > prior.filled
            || observed.terminal && observed.filled < prior.filled
        {
            return Err("private entry conflicts with durable receipt".into());
        }
        if intent.status == mm_core::engine::CommandStatus::Confirmed {
            if observed.filled > prior.filled || observed.terminal && !prior.terminal {
                batch.requires_account_refresh = true;
            }
            if prior.effective_ms.is_some() {
                return Ok(());
            }
            entry.filled = prior.filled;
            entry.terminal = prior.terminal;
        } else {
            entry.filled = entry.filled.max(prior.filled);
            entry.terminal |= prior.terminal;
        }
        entry.placed_ms = prior.placed_ms;
    }
    batch.facts.push(mm_core::input::Fact::Receipt(entry));
    Ok(())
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
    if evidence.event != "ORDER_TRADE_UPDATE"
        || evidence.update.execution.as_deref() != Some("CANCELED")
        || evidence.update.status.as_deref() != Some("CANCELED")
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

/// A decision record with its journal encoding.
type Evaluated = mm_core::engine::Encoded<mm_core::engine::DecisionRecord>;

struct DecisionJob {
    state: std::sync::Arc<mm_core::engine::State>,
    /// The WAL record the state was formed after: the decision's Core epoch.
    core_cut: mm_core::control::model::Watermark,
    cut_ns: u64,
    ingress_receive_ns: Option<u64>,
    cut_available_at: Option<std::time::Instant>,
}

struct FinishedDecision {
    evaluated_hawkes: Option<crate::model_lifecycle::HawkesRevision>,
    sequence: u64,
    cut_ns: u64,
    ingress_receive_ns: Option<u64>,
    evaluated: Result<Evaluated>,
    elapsed_ns: u64,
    cut_to_proposal_ns: Option<u64>,
    cut_to_diff_ns: Option<u64>,
}

/// The economic search off the event thread.
struct DecisionWorker {
    jobs: std::sync::mpsc::Sender<DecisionJob>,
    results: std::sync::mpsc::Receiver<FinishedDecision>,
    submitted_ns: Option<u64>,
    applicable_until_ns: u64,
}

impl DecisionWorker {
    /// `waker`: called when a result is ready, so the event thread applies
    /// it at once instead of at its next turn for another reason.
    fn start(waker: Option<crate::wake::Waker>, clock: Option<DecisionClock>) -> Result<Self> {
        let (jobs, inbox) = std::sync::mpsc::channel::<DecisionJob>();
        let (outbox, results) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("decision".into())
            .spawn(move || {
                // Keep the writer and transport (nice 0) ahead of decisions,
                // but do not schedule expiring cuts as background learning (19).
                crate::model_lifecycle::placement::leave_event_core();
                #[cfg(target_os = "linux")]
                if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 10) } != 0 {
                    crate::model_lifecycle::lower_priority();
                }
                use crate::model_lifecycle::resource_pressure::{check_solver_memory, with_solver_memory};
                while let Ok(DecisionJob { state, core_cut, cut_ns, ingress_receive_ns, cut_available_at }) = inbox.recv() {
                    let started = std::time::Instant::now();
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let now_ns = match clock {
                            Some(clock) => clock.now_ns().ok_or("Unknown: decision clock overflow")?,
                            None => cut_ns,
                        };
                        if now_ns < cut_ns {
                            return Err("Unknown: decision clock regressed".into());
                        }
                        // The search no longer runs on the writer's thread,
                        // so it has no latency of the event loop to protect:
                        // the configured `decision_ms` keeps bounding idle
                        // parking and the network timeout only. What ends
                        // the use of a result is its cut: the record cannot
                        // be applied at or after its review, which is at
                        // most the expiry of the market facts it read
                        // (`State::decide` bounds the search by that review
                        // as well). A search abandoned earlier is repeated
                        // from the start on the next event and yields
                        // nothing, while one that ends later is still bound
                        // to the current cut at commit and each command is
                        // rechecked against the live market before it is
                        // sent. Measured from now, so time spent in the queue
                        // is already gone; the other half of what is left is
                        // for durable application and dispatch before expiry.
                        let freshness = state.market_applicable_until_ns(cut_ns).saturating_sub(now_ns);
                        let budget = freshness / 2;
                        if budget == 0 {
                            return Err("Unknown: market coverage expired in the decision queue".into());
                        }
                        mm_core::control::select::EVENT_THREAD_COMPUTE_BUDGET_NS.with(|cell| cell.set(budget));
                        with_solver_memory(|| state.decide(cut_ns, core_cut, check_solver_memory))
                    })).unwrap_or_else(|_| Err("decision worker panicked".into()));
                    let elapsed = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
                    let cut_to_diff_ns = cut_available_at
                        .and_then(|at| std::time::Instant::now().checked_duration_since(at))
                        .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX));
                    // The journal JSON of the record is encoded here, not
                    // on the event thread that commits it.
                    let result = result.and_then(|record| mm_core::engine::Encoded::of(std::sync::Arc::new(record)));
                    let cut_to_proposal_ns = cut_available_at
                        .and_then(|started_at| result.as_ref().ok().map(|_| started_at))
                        .map(|started_at| {
                            u64::try_from(std::time::Instant::now()
                                .saturating_duration_since(started_at)
                                .as_nanos())
                                .unwrap_or(u64::MAX)
                        });
                    if outbox.send(FinishedDecision {
                        evaluated_hawkes: crate::model_lifecycle::HawkesRevision::installed(&state),
                        sequence: state.sequence,
                        cut_ns, ingress_receive_ns, evaluated: result, elapsed_ns: elapsed,
                        cut_to_proposal_ns,
                        cut_to_diff_ns,
                    }).is_err() {
                        return;
                    }
                    if let Some(waker) = &waker {
                        waker.wake();
                    }
                }
            })
            .map_err(|error| format!("decision worker: {error}"))?;
        Ok(Self { jobs, results, submitted_ns: None, applicable_until_ns: 0 })
    }

    fn submit(
        &mut self,
        (state, core_cut): (std::sync::Arc<mm_core::engine::State>, mm_core::control::model::Watermark),
        cut_ns: u64,
        ingress_receive_ns: Option<u64>,
        clock: Option<DecisionClock>,
    ) -> Result<()> {
        // The scheduler timestamp may precede a long ingress batch. Date
        // this immutable snapshot at submission, preserving receipt times
        // and the original due time. Core rechecks all source expiries.
        let cut_ns = match clock {
            Some(clock) => clock.now_ns().ok_or("decision submission clock overflow")?.max(cut_ns),
            None => cut_ns,
        };
        let cut_available_at = clock.and_then(|clock| clock.instant_at_ns(cut_ns));
        self.applicable_until_ns = state.market_applicable_until_ns(cut_ns);
        self.jobs.send(DecisionJob { state, core_cut, cut_ns, ingress_receive_ns, cut_available_at })
            .map_err(|_| "decision worker stopped")?;
        self.submitted_ns = Some(cut_ns);
        Ok(())
    }

    fn poll(&mut self) -> Result<Option<FinishedDecision>> {
        match self.results.try_recv() {
            Ok(finished) => {
                self.submitted_ns = None;
                Ok(Some(finished))
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => Ok(None),
            Err(std::sync::mpsc::TryRecvError::Disconnected) => Err("decision worker stopped".into()),
        }
    }
}

/// A session copy starts its own worker on first use.
#[derive(Default)]
struct DecisionWorkerSlot(RefCell<Option<DecisionWorker>>);

impl Clone for DecisionWorkerSlot {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl std::fmt::Debug for DecisionWorkerSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DecisionWorkerSlot")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Review {
    Protect,
    Drain,
    Evaluate,
}

mod decision;
mod private_evidence;
mod quotes;
pub(crate) use quotes::PublicArrival;
